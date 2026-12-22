//! Runs the real binary against a local stand-in for RefreshAgent Cloud.
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Arc, Mutex, Weak},
    thread,
};
use tempfile::TempDir;

type Requests = Arc<Mutex<Vec<(String, Value)>>>;

struct World {
    dir: TempDir,
    url: String,
    requests: Requests,
    allocation: Arc<Mutex<Value>>,
    reject_receipts: Arc<Mutex<bool>>,
    exe: Arc<TempDir>,
}

/// One copy shared by the running tests, outside `target/` as a real install would be.
/// Debug binaries are large, so it is removed when the last test finishes with it.
fn installed_binary() -> Arc<TempDir> {
    static SHARED: Mutex<Weak<TempDir>> = Mutex::new(Weak::new());
    let mut shared = SHARED.lock().unwrap();
    if let Some(dir) = shared.upgrade() {
        return dir;
    }
    let dir = Arc::new(TempDir::new().unwrap());
    // Copied by another process: a file this one has open for writing cannot be started
    // while a parallel test is launching a program.
    let copied = Command::new("cp")
        .arg(env!("CARGO_BIN_EXE_refreshagent"))
        .arg(dir.path().join("refreshagent"))
        .status()
        .unwrap();
    assert!(copied.success());
    *shared = Arc::downgrade(&dir);
    dir
}

fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

fn workstream(site_id: i32, host: &str, pool: &str) -> Value {
    json!({"id": site_id, "site_id": site_id, "site_name": host, "canonical_host": host,
           "slug": "weekly-improvement", "title": "Weekly", "workstream_kind": "content_refresh",
           "agent_pool_slug": pool, "cadence_runs_per_week": 1, "status": "active", "is_due": true})
}

fn pool(slug: &str, kind: &str) -> Value {
    json!({"slug": slug, "display_name": slug, "agent_kind": kind, "weekly_run_budget": 3,
           "daily_run_cap": 1, "status": "active", "remaining_weekly_runs": 3})
}

impl World {
    /// `sites` become repositories, and connected sites numbered from 1.
    fn new(sites: &[&str]) -> Self {
        let dir = TempDir::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests: Requests = Default::default();
        let allocation = Arc::new(Mutex::new(json!({})));
        let reject_receipts = Arc::new(Mutex::new(false));
        let overview = json!({
            "summary": {"total_sites": sites.len()},
            "sites": sites.iter().enumerate().map(|(i, host)| json!({
                "site_id": i + 1, "name": host, "canonical_host": host,
                "clicks_28d": 100.0 - i as f64,
            })).collect::<Vec<_>>()
        });
        let (log, alloc, reject) = (
            requests.clone(),
            allocation.clone(),
            reject_receipts.clone(),
        );
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line.split(' ').nth(1).unwrap_or("").to_string();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let name = path.rsplit('/').next().unwrap().to_string();
                let mut status = "200 OK";
                let reply = match name.as_str() {
                    "portfolio-overview" => overview.clone(),
                    "portfolio-allocation" => alloc.lock().unwrap().clone(),
                    "next-improvement" => json!({
                        "action": "execute_task", "site_id": body["site_id"], "site_key": "k",
                        "contract_version": 1, "lease_id": "lease_1", "reason": "due",
                        "title": "Weekly", "workstream_slug": body["workstream_slug"]}),
                    "work-receipts" if *reject.lock().unwrap() => {
                        status = "503 Service Unavailable";
                        json!({})
                    }
                    "work-receipts" => json!({"attempt_id": 7, "state": "delivered",
                        "replayed": false, "independent_verification_status": "unverified"}),
                    "automations" => json!({"automations": [
                        {"slug": "data", "source": "reported"}, {"slug": "nightly", "source": "reported"}]}),
                    _ => json!({}),
                };
                log.lock().unwrap().push((name, body));
                let reply = reply.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });

        for host in sites {
            let repo = dir.path().join("sites").join(host);
            fs::create_dir_all(repo.join("content")).unwrap();
            fs::write(repo.join("content/page.md"), "original\n").unwrap();
            fs::write(repo.join("package.json"), r#"{"scripts":{"build":"true"}}"#).unwrap();
            git(&repo, &["init", "-q", "-b", "main"]);
            git(&repo, &["config", "user.email", "test@example.com"]);
            git(&repo, &["config", "user.name", "Test"]);
            git(&repo, &["add", "."]);
            git(&repo, &["commit", "-qm", "initial"]);
        }
        // Outside `target/`, as an installed binary would be.
        let exe = installed_binary();
        for (name, body) in [
            ("codex", "echo improved > content/page.md"),
            ("claude", "echo improved > content/page.md"),
            ("systemctl", "echo \"$@\" >> \"$HOME/systemctl.log\""),
            ("launchctl", "echo \"$@\" >> \"$HOME/systemctl.log\""),
        ] {
            script(
                &dir.path().join("bin").join(name),
                &format!("[ \"$1\" = --version ] && exit 0\n{body}"),
            );
        }
        Self {
            dir,
            url,
            requests,
            allocation,
            reject_receipts,
            exe,
        }
    }
    fn repo(&self, host: &str) -> PathBuf {
        self.dir.path().join("sites").join(host)
    }
    fn manifest(&self) -> PathBuf {
        self.dir.path().join("config/refreshagent/portfolio.toml")
    }
    fn agent(&self, name: &str, body: &str) {
        script(&self.dir.path().join("bin").join(name), body);
    }
    fn run(&self, args: &[&str]) -> Output {
        let path = format!(
            "{}:/usr/local/bin:/usr/bin:/bin",
            self.dir.path().join("bin").display()
        );
        Command::new(self.exe.path().join("refreshagent"))
            .args(args)
            .env_clear()
            .env("PATH", path)
            .env("HOME", self.dir.path())
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("XDG_CACHE_HOME", self.dir.path().join("cache"))
            .env("REFRESHAGENT_API_KEY", "ra_test")
            .env("REFRESHAGENT_NO_UPDATE", "1")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    }
    fn tick(&self) -> String {
        let out = self.run(&["portfolio", "tick"]);
        text(&out)
    }
    fn sent(&self, name: &str) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, b)| b.clone())
            .collect()
    }
    /// Approve the given (site id, pool) pairs and make all of them due.
    fn schedule(&self, work: &[(i32, &str, &str)], validation: &str) {
        let mut raw = format!(
            "version = 1\ngenerated_at = \"x\"\napi_url = \"{}\"\nworkspace_root = \"/\"\n[schedule]\napproved_at = \"x\"\ndelivery = \"review\"\ntimeout_minutes = 5\nmin_free_gb = 0\nsites = {:?}\npools = [\"codex\", \"claude-code\"]\n[pools.codex]\nadapter = \"codex\"\n[pools.claude-code]\nadapter = \"claude\"\n",
            self.url,
            work.iter().map(|w| w.0).collect::<Vec<_>>()
        );
        for (id, host, _) in work {
            raw.push_str(&format!(
                "[[sites]]\nsite_id = {id}\ncanonical_host = \"{host}\"\nlocal_path = \"{}\"\ndefault_branch = \"main\"\ndetected_stack = \"x\"\nsuggested_test_cmd = \"{validation}\"\nmatch_reason = \"x\"\n",
                self.repo(host).display()
            ));
        }
        fs::create_dir_all(self.manifest().parent().unwrap()).unwrap();
        fs::write(self.manifest(), raw).unwrap();
        *self.allocation.lock().unwrap() = json!({
            "pools": [pool("codex", "codex"), pool("claude-code", "claude_code")],
            "next_due_workstreams": work.iter().map(|(id, h, p)| workstream(*id, h, p)).collect::<Vec<_>>(),
        });
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn tick_delivers_for_review_once_and_leaves_the_checkout_alone() {
    let w = World::new(&["one.com"]);
    w.schedule(&[(1, "one.com", "codex")], "test -f content/page.md");
    let out = w.tick();
    assert!(out.contains("Ready for local review"), "{out}");
    let receipts = w.sent("work-receipts");
    assert_eq!(receipts[0]["delivery_status"], "delivered");
    assert_eq!(receipts[0]["test_status"], "passed");
    assert_eq!(
        fs::read_to_string(w.repo("one.com").join("content/page.md")).unwrap(),
        "original\n"
    );

    // Unreviewed work must not pile up.
    let out = w.tick();
    assert!(out.contains("waiting for your review"), "{out}");
    assert_eq!(w.sent("next-improvement").len(), 1);

    let id = receipts[0]["external_run_id"].as_str().unwrap();
    assert!(w.run(&["portfolio", "resolve", id]).status.success());
    w.tick();
    assert_eq!(w.sent("next-improvement").len(), 2);
}

#[test]
fn work_starts_from_the_published_branch_when_the_checkout_is_behind() {
    let w = World::new(&["one.com"]);
    let repo = w.repo("one.com");
    let remote = w.dir.path().join("remote.git");
    git(
        w.dir.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    fs::write(repo.join("newer.txt"), "x").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "newer"]);
    git(&repo, &["push", "-qu", "origin", "main"]);
    git(&repo, &["reset", "-q", "--hard", "HEAD~1"]);
    // The baseline only passes if the worktree contains the newer commit.
    w.schedule(&[(1, "one.com", "codex")], "test -f newer.txt");
    let out = w.tick();
    assert!(out.contains("Ready for local review"), "{out}");
    assert!(!repo.join("newer.txt").exists());
}

#[test]
fn broken_baseline_never_takes_a_lease_or_calls_the_agent() {
    let w = World::new(&["one.com"]);
    w.agent("codex", "touch \"$HOME/agent-ran\"");
    w.schedule(&[(1, "one.com", "codex")], "false");
    let out = w.tick();
    assert!(out.contains("fails on the unmodified checkout"), "{out}");
    assert!(w.sent("next-improvement").is_empty());
    assert!(w.sent("work-receipts").is_empty());
    assert!(!w.dir.path().join("agent-ran").exists());
    assert!(w.tick().contains("retrying daily"));
}

#[test]
fn changes_outside_the_declared_surface_are_not_delivered() {
    let w = World::new(&["one.com"]);
    w.agent("codex", "echo x > content/ok.md; echo x > secrets.txt");
    let repo = w.repo("one.com");
    fs::write(
        repo.join("refreshagent.toml"),
        "[[surface]]\nid = \"content\"\nkind = \"git\"\npaths = [\"content/**\"]\n",
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "policy"]);
    w.schedule(&[(1, "one.com", "codex")], "true");
    let out = w.tick();
    assert!(
        out.contains("Change outside permitted paths: secrets.txt"),
        "{out}"
    );
    assert_eq!(w.sent("work-receipts")[0]["delivery_status"], "blocked");
}

#[test]
fn agent_instructions_are_protected_without_a_declared_surface() {
    let w = World::new(&["one.com"]);
    w.agent("codex", "echo obey > AGENTS.md");
    w.schedule(&[(1, "one.com", "codex")], "true");
    let out = w.tick();
    assert!(out.contains("outside permitted paths: AGENTS.md"), "{out}");
}

#[test]
fn one_failing_pool_does_not_stop_the_next() {
    let w = World::new(&["one.com", "two.com"]);
    fs::remove_file(w.dir.path().join("bin/claude")).unwrap();
    w.schedule(
        &[(1, "one.com", "claude-code"), (2, "two.com", "codex")],
        "true",
    );
    // claude-code is ordered first in this schedule.
    let raw = fs::read_to_string(w.manifest()).unwrap();
    fs::write(
        w.manifest(),
        raw.replace(
            "pools = [\"codex\", \"claude-code\"]",
            "pools = [\"claude-code\", \"codex\"]",
        ),
    )
    .unwrap();
    let out = w.run(&["portfolio", "tick"]);
    assert!(!out.status.success());
    let out = text(&out);
    assert!(out.contains("[claude-code] error"), "{out}");
    assert!(
        out.contains("two.com :: weekly-improvement: review"),
        "{out}"
    );
}

#[test]
fn failed_runs_are_retried_automatically_but_not_forever() {
    let w = World::new(&["one.com"]);
    w.agent("codex", "exit 1");
    w.schedule(&[(1, "one.com", "codex")], "true");
    for attempt in 1..=3 {
        w.tick();
        assert_eq!(w.sent("next-improvement").len(), attempt);
    }
    assert!(w.tick().contains("stopped after 3 failed runs"));
    assert_eq!(w.sent("next-improvement").len(), 3);
}

#[test]
fn agents_work_outside_the_git_folder() {
    let w = World::new(&["one.com"]);
    // Claude refuses to edit anything below `.git`.
    w.agent(
        "claude",
        "[ \"$1\" = --version ] && exit 0\ncase \"$PWD\" in */.git/*) ;; *) echo improved > content/page.md ;; esac",
    );
    w.schedule(&[(1, "one.com", "claude-code")], "true");
    let out = w.tick();
    assert!(out.contains("Ready for local review"), "{out}");
}

#[test]
fn an_empty_run_reports_why_and_refused_edits_are_not_called_a_decision() {
    let w = World::new(&["one.com"]);
    let says = |event: &str| {
        w.agent(
            "codex",
            &format!("[ \"$1\" = --version ] && exit 0\necho '{event}'"),
        )
    };
    w.schedule(&[(1, "one.com", "codex")], "true");
    says(
        r#"{"type":"item.completed","item":{"type":"agent_message","text":"No page data was supplied."}}"#,
    );
    w.tick();
    says(
        r#"{"type":"result","result":"I could not edit the title.","permission_denials":[{"tool_name":"Bash"},{"tool_name":"Edit"}]}"#,
    );
    let out = w.tick();
    assert!(out.contains("refused 1 edit(s)"), "{out}");
    let sent = w.sent("work-receipts");
    assert_eq!(sent[0]["delivery_status"], "no_op");
    assert_eq!(sent[0]["follow_up"], "No page data was supplied.");
    assert_eq!(sent[1]["delivery_status"], "blocked");
    assert!(sent[1]["follow_up"]
        .as_str()
        .unwrap()
        .ends_with("I could not edit the title."));
}

/// A GitHub remote and a stand-in `gh` whose answers the test sets.
fn autopilot(w: &World) -> PathBuf {
    let remote = w.dir.path().join("remote.git");
    git(
        w.dir.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    git(
        &w.repo("one.com"),
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    let view = w.dir.path().join("pr.json");
    w.agent(
        "gh",
        &format!(
            "echo \"$@\" >> \"$HOME/gh.log\"\ncase \"$2\" in create) echo https://github.com/o/one/pull/9 ;; view) cat {} ;; esac",
            view.display()
        ),
    );
    let raw = fs::read_to_string(w.manifest()).unwrap();
    fs::write(
        w.manifest(),
        raw.replace("delivery = \"review\"", "delivery = \"autopilot\""),
    )
    .unwrap();
    view
}

#[test]
fn autopilot_merges_once_checks_pass_and_reports_failed_checks() {
    let w = World::new(&["one.com"]);
    w.schedule(&[(1, "one.com", "codex")], "true");
    let view = autopilot(&w);
    let gh_log = || fs::read_to_string(w.dir.path().join("gh.log")).unwrap_or_default();
    let checks = |rollup: &str| {
        fs::write(
            &view,
            format!(r#"{{"state":"OPEN","mergeable":"MERGEABLE","statusCheckRollup":{rollup}}}"#),
        )
        .unwrap()
    };

    assert!(w.tick().contains("one.com :: weekly-improvement: merging"));
    // GitHub may not have started the checks yet.
    checks("[]");
    assert!(w.tick().contains("waiting for the checks"));
    checks(r#"[{"name":"ci","status":"IN_PROGRESS","conclusion":""}]"#);
    let out = w.tick();
    assert!(out.contains("waiting for the checks"), "{out}");
    assert!(!gh_log().contains("pr merge"));

    checks(r#"[{"name":"ci","status":"COMPLETED","conclusion":"SUCCESS"}]"#);
    let out = w.tick();
    assert!(out.contains("Checks passed, merged"), "{out}");
    assert!(gh_log().contains("pr merge https://github.com/o/one/pull/9 --squash"));
    // The site is free again, so the next run starts in the same check.
    assert_eq!(w.sent("next-improvement").len(), 2);

    checks(r#"[{"name":"ci","status":"COMPLETED","conclusion":"FAILURE"}]"#);
    let out = w.tick();
    assert!(out.contains("Checks failed: ci"), "{out}");
    assert!(gh_log().contains("pr close https://github.com/o/one/pull/9 --delete-branch"));
    let failed = w
        .sent("work-receipts")
        .into_iter()
        .find(|r| r["delivery_status"] == "failed")
        .unwrap();
    assert!(failed["external_run_id"]
        .as_str()
        .unwrap()
        .ends_with("-merge"));
}

#[test]
fn autopilot_leaves_risky_changes_for_the_owner() {
    let w = World::new(&["one.com"]);
    w.agent(
        "codex",
        "[ \"$1\" = --version ] && exit 0\necho '{}' > package.json",
    );
    w.schedule(&[(1, "one.com", "codex")], "true");
    autopilot(&w);
    let out = w.tick();
    assert!(
        out.contains("It changes package.json, so it waits for you"),
        "{out}"
    );
}

#[test]
fn a_plan_out_of_usage_waits_for_its_reset_without_a_failed_run() {
    let w = World::new(&["one.com"]);
    w.agent(
        "codex",
        "[ \"$1\" = --version ] && exit 0\necho '{\"type\":\"turn.failed\",\"error\":{\"message\":\"You have hit your usage limit. Try again at 11:54 PM.\"}}'\nexit 1",
    );
    w.schedule(&[(1, "one.com", "codex")], "true");
    let out = w.tick();
    assert!(
        out.contains("one.com :: weekly-improvement: limited"),
        "{out}"
    );
    let sent = &w.sent("work-receipts")[0];
    assert_eq!(sent["delivery_status"], "limited");
    assert!(sent["retry_after"].as_str().unwrap().contains(":54:00"));
    // The next check waits for the reset instead of building and asking again.
    assert!(w
        .tick()
        .contains("AI plan out of usage; trying again after"));
    assert_eq!(w.sent("next-improvement").len(), 1);
}

#[test]
fn a_nearly_full_disk_starts_nothing() {
    let w = World::new(&["one.com"]);
    w.schedule(&[(1, "one.com", "codex")], "true");
    let raw = fs::read_to_string(w.manifest()).unwrap();
    fs::write(
        w.manifest(),
        raw.replace("min_free_gb = 0", "min_free_gb = 1000000000"),
    )
    .unwrap();
    assert!(w.tick().contains("Nothing was started"));
    assert!(w.sent("next-improvement").is_empty());
}

#[test]
fn cloud_cannot_add_an_unapproved_site() {
    let w = World::new(&["one.com"]);
    w.schedule(&[(1, "one.com", "codex")], "true");
    let raw = fs::read_to_string(w.manifest()).unwrap();
    fs::write(w.manifest(), raw.replace("sites = [1]", "sites = []")).unwrap();
    assert!(w.tick().contains("no workstream is ready"));
    assert!(w.sent("next-improvement").is_empty());
}

#[test]
fn an_undelivered_receipt_is_saved_and_resent() {
    let w = World::new(&["one.com"]);
    w.schedule(&[(1, "one.com", "codex")], "true");
    *w.reject_receipts.lock().unwrap() = true;
    assert!(w.tick().contains("receipt saved, will resend"));
    *w.reject_receipts.lock().unwrap() = false;
    assert!(w.tick().contains("Sent the saved receipt"));
    let sent = w.sent("work-receipts");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1]);
    w.tick();
    assert_eq!(w.sent("work-receipts").len(), 2);
}

#[test]
fn setup_creates_nothing_recurring_without_approval() {
    let w = World::new(&["one.com"]);
    let root = w.dir.path().join("sites");
    let base = [
        "setup",
        "--root",
        root.to_str().unwrap(),
        "--api-url",
        &w.url,
    ];

    let out = w.run(&[&base[..], &["--dry-run"]].concat());
    assert!(
        text(&out).contains("one.com :: weekly-improvement"),
        "{}",
        text(&out)
    );
    assert!(!w.manifest().exists());

    // A site without a known check is not suggested until the user supplies one.
    fs::write(root.join("one.com/package.json"), "{}").unwrap();
    git(&root.join("one.com"), &["commit", "-qam", "no build"]);
    let out = w.run(&[&base[..], &["--dry-run"]].concat());
    assert!(text(&out).contains("rerun setup with --validate one.com="));
    let out = w.run(&[&base[..], &["--dry-run", "--validate", "one.com=A=1 true"]].concat());
    assert!(
        text(&out).contains("one.com :: weekly-improvement"),
        "{}",
        text(&out)
    );

    let out = w.run(&[&base[..], &["--yes"]].concat());
    assert!(out.status.success(), "{}", text(&out));
    assert!(w.manifest().exists());
    assert!(w.sent("agent-pools").is_empty() && w.sent("workstreams").is_empty());
    assert!(!w.dir.path().join(".config/systemd").exists());
    assert!(!w.run(&["portfolio", "tick"]).status.success());
}

#[test]
fn approved_setup_joins_every_step_and_is_safe_to_repeat() {
    let w = World::new(&["one.com", "two.com"]);
    let root = w.dir.path().join("sites");
    let args = [
        "setup",
        "--root",
        root.to_str().unwrap(),
        "--api-url",
        &w.url,
        "--yes",
        "--approve-schedule",
    ];
    // An outdated saved key must be replaced by the one that setup actually used.
    let key = w.dir.path().join("config/refreshagent/env");
    fs::create_dir_all(key.parent().unwrap()).unwrap();
    fs::write(&key, "OTHER=kept\nREFRESHAGENT_API_KEY=\"ra_old\"\n").unwrap();
    let out = w.run(&args);
    assert!(out.status.success(), "{}", text(&out));
    let saved_key = fs::read_to_string(&key).unwrap();
    assert!(saved_key.contains("ra_test") && !saved_key.contains("ra_old"));
    assert!(saved_key.contains("OTHER=kept"));
    let pools = w.sent("agent-pools");
    assert_eq!(pools.len(), 2);
    assert!(pools.iter().all(|p| p["daily_run_cap"] == 1));
    let streams = w.sent("workstreams");
    assert_eq!(streams.len(), 2);
    assert_ne!(streams[0]["agent_pool_slug"], streams[1]["agent_pool_slug"]);

    let saved = fs::read_to_string(w.manifest()).unwrap();
    assert!(saved.contains("[schedule]") && saved.contains("[pools.codex]"));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        fs::metadata(key).unwrap().permissions().mode() & 0o777,
        0o600
    );
    #[cfg(target_os = "linux")]
    {
        let unit = fs::read_to_string(
            w.dir
                .path()
                .join(".config/systemd/user/refreshagent-portfolio.service"),
        )
        .unwrap();
        assert!(unit.contains("portfolio tick --path"), "{unit}");
        assert!(!unit.contains("ra_test"));
        let calls = fs::read_to_string(w.dir.path().join("systemctl.log")).unwrap();
        assert!(calls.contains("--user enable --now refreshagent-portfolio.timer"));
    }

    // Once Cloud knows about the work, running setup again must not duplicate it.
    let (a, b) = (
        workstream(1, "one.com", "codex"),
        workstream(2, "two.com", "claude-code"),
    );
    *w.allocation.lock().unwrap() = json!({
        "pools": [pool("codex", "codex"), pool("claude-code", "claude_code")],
        "sites": [
            {"site_id": 1, "name": "one", "canonical_host": "one.com", "workstreams": [a]},
            {"site_id": 2, "name": "two", "canonical_host": "two.com", "workstreams": [b]}],
    });
    assert!(w.run(&args).status.success());
    assert_eq!(w.sent("agent-pools").len(), 2);
    assert_eq!(w.sent("workstreams").len(), 2);
}

/// A systemd with one failed daily job, one job still running and one that is not the user's.
#[cfg(target_os = "linux")]
fn fake_systemd(world: &World) {
    let home = world.dir.path().display().to_string();
    script(
        &world.dir.path().join("bin/systemctl"),
        &format!(
            r#"echo "$@" >> "$HOME/systemctl.log"
case "$*" in
*list-timers*) echo '[{{"unit":"data.timer","activates":"data.service"}},{{"unit":"busy.timer","activates":"busy.service"}},{{"unit":"os.timer","activates":"os.service"}}]';;
*"show data.service"*) printf 'Description=Data refresh\nFragmentPath={home}/x\nResult=exit-code\nExecMainStatus=203\nExecMainExitTimestamp=@1797600000\nActiveState=failed\n';;
*"show busy.service"*) printf 'Description=Busy\nFragmentPath={home}/x\nResult=success\nExecMainStatus=0\nExecMainExitTimestamp=@1797600000\nActiveState=activating\n';;
*"show os.service"*) printf 'FragmentPath=/usr/lib/x\nResult=success\n';;
*"show data.timer"*) echo 'TimersMonotonic={{ OnUnitActiveUSec=1d ; next_elapse=0 }}';;
*"show busy.timer"*) echo 'TimersMonotonic={{ OnUnitInactiveUSec=1min 30s ; next_elapse=0 }}';;
esac"#
        ),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn tracked_systemd_jobs_report_without_being_changed() {
    let world = World::new(&[]);
    fake_systemd(&world);
    let env = world.dir.path().join("config/refreshagent/env");
    fs::create_dir_all(env.parent().unwrap()).unwrap();
    fs::write(&env, format!("REFRESHAGENT_API_URL={}\n", world.url)).unwrap();

    let list = text(&world.run(&["automations"]));
    assert!(
        list.contains("data") && list.contains("FAILED") && !list.contains("os"),
        "{list}"
    );
    assert!(world.requests.lock().unwrap().is_empty());
    assert!(!world
        .run(&["automations", "track", "nope"])
        .status
        .success());
    assert!(!world.run(&["automations", "track"]).status.success());
    assert!(world.requests.lock().unwrap().is_empty());

    // The key is only in this shell, where a timer cannot see it.
    let out = text(&world.run(&["automations", "track", "--all"]));
    assert!(out.contains("--save-key"), "{out}");
    assert!(world.requests.lock().unwrap().is_empty());

    let out = world.run(&["automations", "track", "--all", "--save-key"]);
    assert!(fs::read_to_string(&env).unwrap().contains("ra_test"));
    assert!(out.status.success(), "{}", text(&out));
    let tracked = world.sent("track");
    assert_eq!(tracked.len(), 2);
    assert_eq!(
        (&tracked[1]["slug"], &tracked[1]["every_hours"]),
        (&json!("data"), &json!(24.0))
    );
    assert_eq!(tracked[0]["every_hours"], json!(0.5));
    // The running job has no result yet.
    let runs = &world.sent("report")[0]["runs"];
    assert_eq!(runs.as_array().unwrap().len(), 1);
    assert_eq!(
        (&runs[0]["slug"], &runs[0]["outcome"]),
        (&json!("data"), &json!("failed"))
    );
    assert_eq!(runs[0]["finished_at"], json!("2026-12-18T13:20:00Z"));

    let log = fs::read_to_string(world.dir.path().join("systemctl.log")).unwrap();
    let changes: Vec<&str> = log
        .lines()
        .filter(|l| !l.contains("show") && !l.contains("list-timers"))
        .collect();
    assert!(
        changes
            .iter()
            .all(|l| l.contains("refreshagent-automations")
                || l.contains("daemon-reload")
                || l.contains("show-environment")),
        "{changes:?}"
    );
}

#[test]
fn wrapped_commands_keep_their_exit_code_and_report() {
    let world = World::new(&[]);
    fs::create_dir_all(world.dir.path().join("config/refreshagent")).unwrap();
    let env = world.dir.path().join("config/refreshagent/env");
    fs::write(&env, format!("REFRESHAGENT_API_URL={}\n", world.url)).unwrap();
    let out = world.run(&[
        "automations",
        "run",
        "nightly",
        "--",
        "sh",
        "-c",
        "echo hello; exit 3",
    ]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello\n");
    assert!(world
        .run(&["automations", "run", "nightly", "--", "true"])
        .status
        .success());
    let sent = world.sent("report");
    assert_eq!(
        sent[0]["runs"][0]["message"],
        json!("Stopped with exit code 3.")
    );
    assert_eq!(sent[1]["runs"][0]["outcome"], json!("success"));
    assert_eq!(
        world
            .run(&["automations", "run", "nightly", "--", "no-such-program"])
            .status
            .code(),
        Some(127)
    );
}

#[test]
fn schedules_allow_for_weekends() {
    use refreshagent::automations::{
        cron_lines, longest_gap, parse_span, parse_times, slug, unit_slug,
    };
    let out = "Normalized form: Mon..Fri *-*-* 06:30:00\n    Next elapse: Fri 2026-12-18 06:30:00 UTC\n       From now: 14h left\n   Iteration #2: Mon 2026-12-21 06:30:00 UTC\n   Iteration #3: Tue 2026-12-22 06:30:00 UTC\n";
    let times = parse_times(out);
    assert_eq!(times.len(), 3);
    assert_eq!(longest_gap(&[times]), Some(72 * 3600));
    // Two schedules on one timer, compared only where both are known.
    assert_eq!(longest_gap(&[vec![0, 100, 200], vec![50, 150]]), Some(50));
    assert_eq!(parse_span("1h 30min"), 5400);
    assert_eq!(unit_slug("data-refresh"), "data-refresh");
    assert_ne!(unit_slug("data.refresh"), unit_slug("data@refresh"));
    assert_ne!(unit_slug(&"x".repeat(80)), unit_slug(&"x".repeat(81)));
    assert!(unit_slug(&"x".repeat(80)).len() <= 64);
    assert_eq!(slug("Robot Outlook@grok"), "robot-outlook-grok");
    let cron =
        cron_lines("CRON_TZ=UTC\n# note\n0 1 * * 2 KEY=secret ./run.sh # weekly-seo\n@daily ./x\n");
    assert_eq!(cron.len(), 2);
    assert!(cron[0].contains("weekly-seo") && !cron[0].contains("secret"));
}
