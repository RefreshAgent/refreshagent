//! Read how a GitHub Actions workflow went, for work done by a bot that runs somewhere else.
//!
//! Uses the owner's own `gh` login and only sends GET requests. The bot needs no new access.

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Watch {
    pub repo: String,
    pub workflow: String,
    pub branch: String,
    /// Only commits that change this path count as the bot's work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Only jobs whose name starts with this count as the bot's work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    /// The last commit that passed and was reported. Later runs cannot change its result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// "success", "no_change" or "failed".
    pub result: &'static str,
    pub message: String,
    pub finished_at: DateTime<Utc>,
    /// The same work always gets the same ID, so it counts once.
    pub id: String,
    /// The commit this result settles for good.
    pub settles: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Run {
    pub id: u64,
    pub head_sha: String,
    pub event: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Job {
    pub name: String,
    pub conclusion: Option<String>,
}

impl Run {
    fn passed(&self) -> bool {
        self.conclusion.as_deref() == Some("success")
    }
    /// Cancelled and skipped runs say nothing about the work.
    fn failed(&self) -> bool {
        failed(self.conclusion.as_deref())
    }
}

fn failed(conclusion: Option<&str>) -> bool {
    matches!(
        conclusion,
        Some("failure" | "timed_out" | "startup_failure" | "action_required")
    )
}

impl Watch {
    pub fn check(&self) -> Result<()> {
        let plain = |s: &str| {
            !s.is_empty()
                && !s.starts_with('.')
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        };
        match self.repo.split('/').collect::<Vec<_>>()[..] {
            [owner, name] if plain(owner) && plain(name) => {}
            _ => bail!("Write the repository as OWNER/REPO."),
        }
        if !plain(&self.workflow) {
            bail!("Use the workflow's file name, e.g. deploy.yml.");
        }
        if self.path.is_some() && self.job.is_some() {
            bail!("Use --path or --job, not both.");
        }
        Ok(())
    }

    fn get<T: DeserializeOwned>(&self, path: &str, fields: &[(&str, &str)]) -> Result<T> {
        let mut command = Command::new("gh");
        command.args(["api", "--method", "GET"]);
        command.arg(format!("repos/{}/{path}", self.repo).trim_end_matches('/'));
        for (key, value) in fields {
            command.args(["--raw-field", &format!("{key}={value}")]);
        }
        let out = command
            .env("GH_PROMPT_DISABLED", "1")
            .output()
            .context("Cannot run gh. Install the GitHub CLI and run `gh auth login`.")?;
        if !out.status.success() {
            let error = String::from_utf8_lossy(&out.stderr);
            bail!(
                "GitHub did not answer for {}: {}",
                self.repo,
                error.lines().next().unwrap_or("unknown error")
            );
        }
        serde_json::from_slice(&out.stdout).context("Cannot read GitHub's answer")
    }

    pub fn default_branch(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Repo {
            default_branch: String,
        }
        Ok(self.get::<Repo>("", &[])?.default_branch)
    }

    /// The latest result, or None while nothing has finished yet.
    pub fn latest(&self) -> Result<Option<Outcome>> {
        #[derive(Deserialize)]
        struct Runs {
            workflow_runs: Vec<Run>,
        }
        let mut runs = self
            .get::<Runs>(
                &format!("actions/workflows/{}/runs", self.workflow),
                &[("branch", &self.branch), ("per_page", "100")],
            )?
            .workflow_runs;
        // A pull request can come from a branch with the same name.
        runs.retain(|r| !r.event.starts_with("pull_request"));
        runs.sort_by_key(|r| (r.created_at, r.id));
        if let Some(path) = &self.path {
            return self.latest_commit(path, &runs);
        }
        let Some(run) = runs.iter().rev().find(|r| r.passed() || r.failed()) else {
            return Ok(None);
        };
        let jobs = match &self.job {
            None => vec![],
            Some(_) => {
                #[derive(Deserialize)]
                struct Jobs {
                    jobs: Vec<Job>,
                }
                let mut all = vec![];
                // GitHub allows at most 256 jobs per matrix, so 20 pages is far above normal use.
                for page in 1..=20 {
                    let page = page.to_string();
                    let found = self.get::<Jobs>(
                        &format!("actions/runs/{}/jobs", run.id),
                        &[("per_page", "100"), ("page", &page)],
                    )?;
                    let full = found.jobs.len() == 100;
                    all.extend(found.jobs);
                    if !full {
                        break;
                    }
                }
                all
            }
        };
        Ok(Some(judge_run(run, self.job.as_deref(), &jobs)))
    }

    fn latest_commit(&self, path: &str, runs: &[Run]) -> Result<Option<Outcome>> {
        #[derive(Deserialize)]
        struct Person {
            date: DateTime<Utc>,
        }
        #[derive(Deserialize)]
        struct Detail {
            message: String,
            committer: Person,
        }
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
            commit: Detail,
        }
        #[derive(Deserialize)]
        struct Compare {
            status: String,
        }
        let commits: Vec<Commit> = self.get(
            "commits",
            &[("sha", &self.branch), ("path", path), ("per_page", "1")],
        )?;
        let Some(commit) = commits.first() else {
            return Ok(None);
        };
        if self.settled.as_ref() == Some(&commit.sha) {
            return Ok(None);
        }
        let title = commit.commit.message.lines().next().unwrap_or_default();
        judge_commit(
            &commit.sha,
            title,
            commit.commit.committer.date,
            runs,
            |run| {
                if run.head_sha == commit.sha {
                    return Ok(true);
                }
                let compare: Compare = self.get(
                    &format!("compare/{}...{}", commit.sha, run.head_sha),
                    &[("per_page", "1")],
                )?;
                Ok(compare.status == "ahead")
            },
        )
    }
}

fn shorten(text: &str) -> String {
    text.chars().take(140).collect()
}

/// `runs` are oldest first. A later run that includes the commit settles it, so work that was
/// blocked and then fixed counts once, as a success.
pub fn judge_commit(
    sha: &str,
    title: &str,
    committed_at: DateTime<Utc>,
    runs: &[Run],
    mut includes: impl FnMut(&Run) -> Result<bool>,
) -> Result<Option<Outcome>> {
    let short: String = sha.chars().take(7).collect();
    let title = shorten(title);
    let (mut last_failure, mut waiting) = (None, false);
    for run in runs.iter().filter(|r| r.created_at >= committed_at) {
        let finished = run.status == "completed";
        if (finished && !run.passed() && !run.failed()) || !includes(run)? {
            continue;
        }
        if run.passed() {
            return Ok(Some(Outcome {
                result: "success",
                message: format!("Passed: {title} ({short})"),
                finished_at: run.updated_at,
                id: format!("{sha}:passed"),
                settles: Some(sha.into()),
            }));
        }
        waiting = !finished;
        if finished {
            last_failure = Some(run);
        }
    }
    // A newer run may still fix it, so say nothing until that finishes.
    Ok(last_failure.filter(|_| !waiting).map(|run| Outcome {
        result: "failed",
        message: format!("Blocked by a failed check: {title} ({short})"),
        finished_at: run.updated_at,
        id: format!("{sha}:failed"),
        settles: None,
    }))
}

pub fn judge_run(run: &Run, prefix: Option<&str>, jobs: &[Job]) -> Outcome {
    let names = |wanted: &dyn Fn(Option<&str>) -> bool| -> Vec<&str> {
        jobs.iter()
            .filter(|j| prefix.is_some_and(|p| j.name.starts_with(p)))
            .filter(|j| wanted(j.conclusion.as_deref()))
            .map(|j| j.name.as_str())
            .collect()
    };
    let list = |names: &[&str]| {
        let shown: Vec<&str> = names.iter().take(6).copied().collect();
        let more = names.len().saturating_sub(shown.len());
        let rest = if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        };
        format!("{}{rest}", shown.join(", "))
    };
    let (blocked, passed) = (names(&|c| failed(c)), names(&|c| c == Some("success")));
    let (result, message) = if !blocked.is_empty() {
        let found = format!("{} blocked: {}", blocked.len(), list(&blocked));
        ("failed", found)
    } else if run.failed() {
        ("failed", "The GitHub workflow failed.".to_string())
    } else if prefix.is_none() {
        ("success", "The GitHub workflow passed.".to_string())
    } else if !passed.is_empty() {
        let found = format!("{} passed: {}", passed.len(), list(&passed));
        ("success", found)
    } else {
        ("no_change", "No work was waiting.".to_string())
    };
    Outcome {
        result,
        message,
        finished_at: run.updated_at,
        id: format!("run-{}", run.id),
        settles: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minute: u32) -> DateTime<Utc> {
        format!("2026-12-20T04:{minute:02}:00Z").parse().unwrap()
    }

    fn run(id: u64, sha: &str, minute: u32, conclusion: Option<&str>) -> Run {
        Run {
            id,
            head_sha: sha.into(),
            event: "push".into(),
            status: if conclusion.is_some() {
                "completed"
            } else {
                "in_progress"
            }
            .into(),
            conclusion: conclusion.map(Into::into),
            created_at: at(minute),
            updated_at: at(minute + 1),
        }
    }

    fn judge(runs: &[Run]) -> Option<Outcome> {
        judge_commit("abcdef123", "Add a pub", at(10), runs, |r| {
            Ok(r.head_sha != "other")
        })
        .unwrap()
    }

    #[test]
    fn a_later_fix_counts_once_as_a_success() {
        let blocked = run(2, "abcdef123", 10, Some("failure"));
        let mut runs = vec![run(1, "older", 5, Some("success")), blocked];
        let first = judge(&runs).unwrap();
        assert_eq!((first.result, first.settles.is_none()), ("failed", true));
        assert!(first.message.contains("Add a pub (abcdef1)"));
        // The fix is still running, then passes. Later passes do not change the result.
        runs.push(run(3, "fix", 12, None));
        assert_eq!(judge(&runs), None);
        runs[2] = run(3, "fix", 12, Some("success"));
        let fixed = judge(&runs).unwrap();
        assert_eq!((fixed.result, fixed.finished_at), ("success", at(13)));
        assert_eq!(fixed.settles.as_deref(), Some("abcdef123"));
        runs.push(run(4, "unrelated", 20, Some("success")));
        runs.push(run(5, "unrelated", 30, Some("failure")));
        assert_eq!(judge(&runs), Some(fixed));
    }

    #[test]
    fn runs_without_the_commit_or_cancelled_runs_prove_nothing() {
        assert_eq!(judge(&[]), None);
        assert_eq!(judge(&[run(1, "other", 12, Some("success"))]), None);
        assert_eq!(judge(&[run(1, "abcdef123", 10, Some("cancelled"))]), None);
    }

    #[test]
    fn only_the_chosen_jobs_count_as_work() {
        let job = |name: &str, conclusion: &str| Job {
            name: name.into(),
            conclusion: Some(conclusion.into()),
        };
        let check = |conclusion: &str, jobs: &[Job]| {
            judge_run(&run(9, "a", 1, Some(conclusion)), Some("process ("), jobs)
        };
        let blocked = check(
            "failure",
            &[
                job("test", "success"),
                job("process (a)", "failure"),
                job("process (b)", "success"),
            ],
        );
        assert_eq!(
            (blocked.result, blocked.message.as_str()),
            ("failed", "1 blocked: process (a)")
        );
        // A green check with nothing to do is not proof that the bot worked.
        let idle = check(
            "success",
            &[job("test", "success"), job("process", "skipped")],
        );
        assert_eq!(idle.result, "no_change");
        assert_eq!(check("failure", &[job("test", "failure")]).result, "failed");
        assert_eq!(
            check("success", &[job("process (b)", "success")]).result,
            "success"
        );
    }

    /// Reads real repositories: GITHUB_WATCH='{"repo":..}' cargo test -- --ignored --nocapture
    #[test]
    #[ignore]
    fn reads_a_real_workflow() {
        let mut watch: Watch =
            serde_json::from_str(&std::env::var("GITHUB_WATCH").unwrap()).unwrap();
        watch.check().unwrap();
        if watch.branch.is_empty() {
            watch.branch = watch.default_branch().unwrap();
        }
        println!("{} {:#?}", watch.branch, watch.latest().unwrap());
    }

    #[test]
    fn only_plain_names_reach_github() {
        let watch = |repo: &str, workflow: &str| Watch {
            repo: repo.into(),
            workflow: workflow.into(),
            branch: "main".into(),
            path: None,
            job: None,
            settled: None,
        };
        assert!(watch("owner/site", "deploy.yml").check().is_ok());
        for (repo, workflow) in [
            ("site", "a.yml"),
            ("a/b/c", "a.yml"),
            ("a/..", "a.yml"),
            ("a/b", "../x"),
        ] {
            assert!(watch(repo, workflow).check().is_err());
        }
    }
}
