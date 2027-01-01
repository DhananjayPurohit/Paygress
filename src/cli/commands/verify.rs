// `paygress-cli verify` — run one deterministic command on several
// independent providers and compare what they return.
//
// Agreement between operators who cannot see each other's work is evidence
// a single machine cannot produce. On commodity hardware, with no TEE to
// attest to anything, that agreement is the thing a buyer can actually
// check. Exits non-zero unless the providers agree.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Args;
use colored::Colorize;
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::batch::{
    self, fan_out_spawns, manifest_entry, BatchArgs, FanOutConfig, ShardManifestEntry, ShardStatus,
};
use crate::exec_client::{call_exec, ExecRequest, ExecResponse, ExecTarget};
use crate::util::{get_or_create_identity, parse_relays};

/// Port label the agent-sandbox template publishes its exec server on.
const EXEC_PORT_LABEL: &str = "sandbox-exec";

/// The exec server answers a moment after the spawn response, once the
/// provider has written EXEC_USER/EXEC_PASS into it.
const EXEC_ATTEMPTS: usize = 5;
const EXEC_RETRY_DELAY: Duration = Duration::from_secs(3);

#[derive(Args)]
pub struct VerifyArgs {
    /// Every spawn flag `batch` takes; pass `--provider` once per machine
    /// whose answer should count as an independent one.
    #[command(flatten)]
    pub batch: BatchArgs,

    /// Command to run on every provider, via `bash -lc` in the sandbox.
    /// It must be deterministic: the same inputs must give the same stdout
    /// on any machine, or honest providers will look like they disagree.
    #[arg(short, long)]
    pub command: String,

    /// Per-shard command timeout (seconds)
    #[arg(long, default_value_t = 300)]
    pub exec_timeout_secs: u64,

    /// Working directory for the command (sandbox default: /workspace)
    #[arg(long)]
    pub working_dir: Option<String>,
}

/// Serialized names are a stable contract — CI gates match on them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Two or more independent providers returned the same result.
    Agree,
    /// Providers returned different results. One of them is wrong.
    Disagree,
    /// Too few independent providers answered to compare anything.
    Inconclusive,
}

/// Serialized names are a stable contract — CI gates match on them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShardOutcome {
    /// The command ran and returned a result to compare.
    Answered,
    /// No pod: the shard never reached a provider.
    SpawnFailed,
    /// Pod, but no answer: the command never ran or never came back.
    ExecFailed,
}

impl ShardOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            ShardOutcome::Answered => "answered",
            ShardOutcome::SpawnFailed => "spawn_failed",
            ShardOutcome::ExecFailed => "exec_failed",
        }
    }
}

/// Stable schema.
#[derive(Debug, Clone, Serialize)]
pub struct VerifyShard {
    pub index: usize,
    pub provider: Option<String>,
    pub outcome: ShardOutcome,
    pub digest: Option<String>,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<u64>,
    pub timed_out: Option<bool>,
    /// Kept in full: on a disagreement this is the evidence, and truncated
    /// evidence cannot be diffed.
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub error: Option<String>,
}

/// Stable schema.
#[derive(Debug, Clone, Serialize)]
pub struct ResultGroup {
    pub digest: String,
    pub exit_code: i32,
    pub shard_count: usize,
    /// Distinct providers that returned this result.
    pub providers: Vec<String>,
}

/// Stable schema.
#[derive(Debug, Clone, Serialize)]
pub struct VerifyReport {
    pub command: String,
    pub providers: Vec<String>,
    pub verdict: Verdict,
    pub shard_count: usize,
    pub answered_count: usize,
    /// Providers that answered, counted once each. Two shards on one
    /// provider agreeing is not evidence, so this is what the verdict uses.
    pub answered_providers: usize,
    pub groups: Vec<ResultGroup>,
    pub shards: Vec<VerifyShard>,
}

/// Domain-separated so a result cannot collide with another hash in the
/// protocol, and exit-code-sensitive so a failing command never matches a
/// passing one that printed the same thing.
fn result_digest(exit_code: i32, stdout: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"paygress-verify-v1");
    h.update(exit_code.to_le_bytes());
    // Shells disagree about the trailing newline; that is never the signal.
    h.update(stdout.trim_end().as_bytes());
    hex::encode(h.finalize())
}

/// Groups the answers by digest, largest group first, and reads the verdict
/// off the grouping. Pure, so the decision that gates a CI run is testable
/// without a provider.
fn classify(shards: &[VerifyShard]) -> (Verdict, Vec<ResultGroup>) {
    let mut by_digest: HashMap<&str, ResultGroup> = HashMap::new();
    for s in shards {
        let (Some(digest), Some(exit_code)) = (s.digest.as_deref(), s.exit_code) else {
            continue;
        };
        let group = by_digest.entry(digest).or_insert_with(|| ResultGroup {
            digest: digest.to_string(),
            exit_code,
            shard_count: 0,
            providers: Vec::new(),
        });
        group.shard_count += 1;
        if let Some(p) = s.provider.as_deref() {
            if !group.providers.iter().any(|q| q == p) {
                group.providers.push(p.to_string());
            }
        }
    }

    let mut groups: Vec<ResultGroup> = by_digest.into_values().collect();
    // Largest first, then by digest so equal groups print in a stable order.
    groups.sort_by(|a, b| {
        b.shard_count
            .cmp(&a.shard_count)
            .then_with(|| a.digest.cmp(&b.digest))
    });

    let verdict = if groups.len() > 1 {
        Verdict::Disagree
    } else if answered_providers(shards) >= 2 {
        Verdict::Agree
    } else {
        Verdict::Inconclusive
    };
    (verdict, groups)
}

/// Distinct providers that returned a result.
fn answered_providers(shards: &[VerifyShard]) -> usize {
    let mut seen: Vec<&str> = Vec::new();
    for s in shards {
        if s.digest.is_none() {
            continue;
        }
        if let Some(p) = s.provider.as_deref() {
            if !seen.contains(&p) {
                seen.push(p);
            }
        }
    }
    seen.len()
}

/// The exec server's published host port for this shard.
fn exec_port(entry: &ShardManifestEntry) -> Option<u16> {
    entry
        .template_ports
        .iter()
        .find(|p| p.label == EXEC_PORT_LABEL)
        .map(|p| p.host_port)
}

/// Only transport and HTTP failures retry; a command that ran and exited
/// non-zero is an answer, not a failure to reach.
async fn exec_with_retry(
    host: &str,
    port: u16,
    user: &str,
    pass: &str,
    request: &ExecRequest,
    total_timeout: Duration,
) -> Result<ExecResponse> {
    let target = ExecTarget {
        host,
        port,
        user,
        pass,
    };
    let mut last: Option<anyhow::Error> = None;
    for attempt in 1..=EXEC_ATTEMPTS {
        match call_exec(target, request, total_timeout).await {
            Ok(r) => return Ok(r),
            Err(e) => {
                last = Some(e);
                if attempt < EXEC_ATTEMPTS {
                    tokio::time::sleep(EXEC_RETRY_DELAY).await;
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("exec never attempted")))
}

/// Turns a spawned shard into an answer, or into the reason there isn't one.
fn shard_from_exec(entry: &ShardManifestEntry, result: Result<ExecResponse>) -> VerifyShard {
    let base = VerifyShard {
        index: entry.index,
        provider: entry.provider.clone(),
        outcome: ShardOutcome::ExecFailed,
        digest: None,
        exit_code: None,
        duration_ms: None,
        timed_out: None,
        stdout: None,
        stderr: None,
        error: None,
    };
    match result {
        Ok(r) => VerifyShard {
            outcome: ShardOutcome::Answered,
            digest: Some(result_digest(r.exit_code, &r.stdout)),
            exit_code: Some(r.exit_code),
            duration_ms: Some(r.duration_ms),
            timed_out: Some(r.timed_out),
            stdout: Some(r.stdout),
            stderr: Some(r.stderr),
            ..base
        },
        Err(e) => VerifyShard {
            error: Some(e.to_string()),
            ..base
        },
    }
}

pub async fn execute(args: VerifyArgs, _verbose: bool) -> Result<()> {
    let VerifyArgs {
        batch: batch_args,
        command,
        exec_timeout_secs,
        working_dir,
    } = args;

    if batch_args.providers.is_empty() {
        anyhow::bail!("at least one --provider is required");
    }
    if batch_args.providers.len() < 2 {
        eprintln!(
            "{} one provider cannot verify itself; the verdict will be inconclusive",
            "[warning]".yellow()
        );
    }

    let tokens = batch::materialize_tokens(&batch_args).await?;
    let n = tokens.len();
    let providers = batch_args.providers.clone();
    let output = batch_args
        .output
        .clone()
        .unwrap_or_else(|| PathBuf::from("./paygress-verify"));

    let cfg = FanOutConfig {
        providers: providers.clone(),
        tier: batch_args.tier.clone(),
        template: batch_args.template.clone(),
        image: batch_args.image.clone(),
        timeout_secs: batch_args.timeout_secs,
        isolation_level: batch_args.isolation_level,
        relays: parse_relays(batch_args.relays.clone()),
        nostr_key: get_or_create_identity(batch_args.nostr_key.clone())?,
    };

    println!("{}", "Paygress Cross-Provider Verification".blue().bold());
    println!("{}", "-".repeat(60).blue());
    for (i, p) in providers.iter().enumerate() {
        let label = if i == 0 { "Providers:" } else { "" };
        println!("  {:<12} {}", label, p.cyan());
    }
    println!("  {:<12} {}", "Command:", command.cyan());
    println!("  {:<12} {}", "Template:", cfg.template);
    println!("  {:<12} {}", "Shards:", n);
    println!();

    let mut entries: Vec<ShardManifestEntry> = fan_out_spawns(&cfg, tokens)
        .await
        .into_iter()
        .map(|r| manifest_entry(&cfg, r))
        .collect();
    entries.sort_by_key(|e| e.index);

    let request = ExecRequest {
        command: command.clone(),
        timeout_secs: Some(exec_timeout_secs),
        working_dir: working_dir.clone(),
    };
    // 5s of headroom so the server reports its own `timed_out` first.
    let total_timeout = Duration::from_secs(exec_timeout_secs.saturating_add(5));

    let mut handles = Vec::with_capacity(entries.len());
    for entry in &entries {
        if entry.status != ShardStatus::Spawned {
            continue;
        }
        let (Some(host), Some(port), Some(user), Some(pass)) = (
            entry.host.clone(),
            exec_port(entry),
            entry.ssh_user.clone(),
            entry.ssh_pass.clone(),
        ) else {
            continue;
        };
        let index = entry.index;
        let request = request.clone();
        handles.push(tokio::spawn(async move {
            let r = exec_with_retry(&host, port, &user, &pass, &request, total_timeout).await;
            (index, r)
        }));
    }

    let mut answers: HashMap<usize, Result<ExecResponse>> = HashMap::new();
    for h in handles {
        match h.await {
            Ok((index, r)) => {
                answers.insert(index, r);
            }
            Err(e) => eprintln!("{} exec task panicked: {}", "[error]".red(), e),
        }
    }

    let shards: Vec<VerifyShard> = entries
        .iter()
        .map(|entry| {
            if entry.status != ShardStatus::Spawned {
                return VerifyShard {
                    index: entry.index,
                    provider: entry.provider.clone(),
                    outcome: ShardOutcome::SpawnFailed,
                    digest: None,
                    exit_code: None,
                    duration_ms: None,
                    timed_out: None,
                    stdout: None,
                    stderr: None,
                    error: Some(
                        entry
                            .error_message
                            .clone()
                            .unwrap_or_else(|| entry.status.as_str().to_string()),
                    ),
                };
            }
            let result = answers.remove(&entry.index).unwrap_or_else(|| {
                Err(anyhow::anyhow!(
                    "no `{}` port in the spawn response; does this template run an exec server?",
                    EXEC_PORT_LABEL
                ))
            });
            shard_from_exec(entry, result)
        })
        .collect();

    let (verdict, groups) = classify(&shards);
    let answered_count = shards
        .iter()
        .filter(|s| s.outcome == ShardOutcome::Answered)
        .count();
    let report = VerifyReport {
        command,
        providers,
        verdict,
        shard_count: n,
        answered_count,
        answered_providers: answered_providers(&shards),
        groups,
        shards,
    };

    std::fs::create_dir_all(&output)
        .with_context(|| format!("failed to create {}", output.display()))?;
    let report_path = output.join("verify.json");
    std::fs::write(&report_path, serde_json::to_string_pretty(&report)?)
        .with_context(|| format!("failed to write {}", report_path.display()))?;

    print_report(&report, &report_path);

    match report.verdict {
        Verdict::Agree => Ok(()),
        Verdict::Disagree => anyhow::bail!(
            "providers disagree: {} distinct results (see {})",
            report.groups.len(),
            report_path.display()
        ),
        Verdict::Inconclusive => anyhow::bail!(
            "inconclusive: {} independent provider(s) answered, 2 are needed to compare",
            report.answered_providers
        ),
    }
}

/// Short enough to scan a column of, long enough that a collision is not
/// the explanation for two shards matching.
fn short_digest(digest: &str) -> String {
    digest.chars().take(12).collect()
}

fn print_report(report: &VerifyReport, report_path: &std::path::Path) {
    println!("{}", "Per-shard results:".bold());
    for s in &report.shards {
        let provider: String = s
            .provider
            .as_deref()
            .unwrap_or("-")
            .chars()
            .take(14)
            .collect();
        match s.outcome {
            ShardOutcome::Answered => println!(
                "  shard-{:<3} {:<14} {:<10} {}  exit={} {}ms",
                s.index,
                provider,
                s.outcome.as_str().green(),
                short_digest(s.digest.as_deref().unwrap_or("")),
                s.exit_code.unwrap_or_default(),
                s.duration_ms.unwrap_or_default(),
            ),
            _ => println!(
                "  shard-{:<3} {:<14} {:<10} {}",
                s.index,
                provider,
                s.outcome.as_str().red(),
                s.error.as_deref().unwrap_or(""),
            ),
        }
    }

    println!();
    println!("{}", "-".repeat(60).blue());
    let headline = match report.verdict {
        Verdict::Agree => format!(
            "{} — {} independent providers returned the same result",
            "AGREE".green().bold(),
            report.answered_providers
        ),
        Verdict::Disagree => format!(
            "{} — {} distinct results across {} providers",
            "DISAGREE".red().bold(),
            report.groups.len(),
            report.answered_providers
        ),
        Verdict::Inconclusive => format!(
            "{} — {} independent provider(s) answered",
            "INCONCLUSIVE".yellow().bold(),
            report.answered_providers
        ),
    };
    println!("{}: {}", "Verdict".bold(), headline);

    if report.verdict == Verdict::Disagree {
        for g in &report.groups {
            println!(
                "  {}  {} shard(s)  exit={}  {}",
                short_digest(&g.digest),
                g.shard_count,
                g.exit_code,
                g.providers.join(", ")
            );
        }
        println!(
            "  Compare the stdout of each group in {}",
            report_path.display()
        );
    } else {
        println!("  Report: {}", report_path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answered(index: usize, provider: &str, exit_code: i32, stdout: &str) -> VerifyShard {
        VerifyShard {
            index,
            provider: Some(provider.to_string()),
            outcome: ShardOutcome::Answered,
            digest: Some(result_digest(exit_code, stdout)),
            exit_code: Some(exit_code),
            duration_ms: Some(1),
            timed_out: Some(false),
            stdout: Some(stdout.to_string()),
            stderr: Some(String::new()),
            error: None,
        }
    }

    fn failed(index: usize, provider: &str) -> VerifyShard {
        VerifyShard {
            index,
            provider: Some(provider.to_string()),
            outcome: ShardOutcome::SpawnFailed,
            digest: None,
            exit_code: None,
            duration_ms: None,
            timed_out: None,
            stdout: None,
            stderr: None,
            error: Some("offline".to_string()),
        }
    }

    #[test]
    fn digest_ignores_the_trailing_newline() {
        assert_eq!(result_digest(0, "deadbeef\n"), result_digest(0, "deadbeef"));
        assert_eq!(
            result_digest(0, "deadbeef\n\n"),
            result_digest(0, "deadbeef")
        );
    }

    #[test]
    fn digest_separates_a_failing_run_from_a_passing_one() {
        assert_ne!(result_digest(0, "same"), result_digest(1, "same"));
    }

    #[test]
    fn digest_separates_different_output() {
        assert_ne!(result_digest(0, "a"), result_digest(0, "b"));
    }

    #[test]
    fn two_providers_with_one_result_agree() {
        let shards = vec![
            answered(0, "npub1a", 0, "hash"),
            answered(1, "npub1b", 0, "hash"),
        ];
        let (verdict, groups) = classify(&shards);
        assert_eq!(verdict, Verdict::Agree);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].shard_count, 2);
        assert_eq!(groups[0].providers, ["npub1a", "npub1b"]);
    }

    #[test]
    fn differing_output_disagrees() {
        let shards = vec![
            answered(0, "npub1a", 0, "hash-one"),
            answered(1, "npub1b", 0, "hash-two"),
        ];
        let (verdict, groups) = classify(&shards);
        assert_eq!(verdict, Verdict::Disagree);
        assert_eq!(groups.len(), 2);
    }

    #[test]
    fn a_differing_exit_code_disagrees_even_with_identical_output() {
        let shards = vec![
            answered(0, "npub1a", 0, "out"),
            answered(1, "npub1b", 2, "out"),
        ];
        assert_eq!(classify(&shards).0, Verdict::Disagree);
    }

    #[test]
    fn one_provider_agreeing_with_itself_is_not_evidence() {
        // Both shards landed on the same machine, so nothing was checked.
        let shards = vec![
            answered(0, "npub1a", 0, "hash"),
            answered(1, "npub1a", 0, "hash"),
        ];
        let (verdict, groups) = classify(&shards);
        assert_eq!(verdict, Verdict::Inconclusive);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].providers, ["npub1a"]);
    }

    #[test]
    fn a_single_answer_is_inconclusive() {
        let shards = vec![answered(0, "npub1a", 0, "hash"), failed(1, "npub1b")];
        assert_eq!(classify(&shards).0, Verdict::Inconclusive);
    }

    #[test]
    fn no_answers_at_all_are_inconclusive() {
        let shards = vec![failed(0, "npub1a"), failed(1, "npub1b")];
        let (verdict, groups) = classify(&shards);
        assert_eq!(verdict, Verdict::Inconclusive);
        assert!(groups.is_empty());
    }

    #[test]
    fn a_minority_result_does_not_outvote_the_majority_in_the_report() {
        // Ordering matters: an operator reads the first group as the one
        // most machines produced.
        let shards = vec![
            answered(0, "npub1a", 0, "good"),
            answered(1, "npub1b", 0, "good"),
            answered(2, "npub1c", 0, "bad"),
        ];
        let (verdict, groups) = classify(&shards);
        assert_eq!(verdict, Verdict::Disagree);
        assert_eq!(groups[0].shard_count, 2);
        assert_eq!(groups[1].providers, ["npub1c"]);
    }

    #[test]
    fn exec_port_is_read_from_the_label_not_the_position() {
        use paygress::nostr::TemplateAccessPort;
        let entry = ShardManifestEntry {
            index: 0,
            provider: Some("npub1a".to_string()),
            status: ShardStatus::Spawned,
            host: Some("1.2.3.4".to_string()),
            ssh_port: Some(30022),
            ssh_user: Some("user".to_string()),
            ssh_pass: Some("pw".to_string()),
            pod_id: Some("pod-1".to_string()),
            expires_at: None,
            template_ports: vec![
                TemplateAccessPort {
                    host_port: 31000,
                    container_port: 9000,
                    protocol: "http".to_string(),
                    label: "metrics".to_string(),
                },
                TemplateAccessPort {
                    host_port: 31001,
                    container_port: 8080,
                    protocol: "http".to_string(),
                    label: EXEC_PORT_LABEL.to_string(),
                },
            ],
            error_type: None,
            error_message: None,
        };
        assert_eq!(exec_port(&entry), Some(31001));
    }

    #[test]
    fn a_template_without_an_exec_server_has_no_port() {
        let entry = ShardManifestEntry {
            index: 0,
            provider: None,
            status: ShardStatus::Spawned,
            host: None,
            ssh_port: None,
            ssh_user: None,
            ssh_pass: None,
            pod_id: None,
            expires_at: None,
            template_ports: Vec::new(),
            error_type: None,
            error_message: None,
        };
        assert_eq!(exec_port(&entry), None);
    }
}
