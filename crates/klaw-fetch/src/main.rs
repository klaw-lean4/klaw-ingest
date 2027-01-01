mod fetcher;
mod fsutil;
mod nts;
mod rate;
mod targets;
mod xml_util;

use anyhow::{anyhow, Context, Result};
use chrono::Local;
use clap::{Parser, ValueEnum};
use fetcher::{run_target, FetchConfig, StatusStore, TargetRunError};
use rate::RateLimiter;
use reqwest::Client;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use targets::{
    find_target, NtsMode, TargetMode, TargetSpec, Tier, DEFERRED_TARGETS, TARGETS,
};
use url::Url;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TierFilter {
    Existing,
    Core,
    Bulk,
    All,
}

#[derive(Debug, Parser)]
#[command(name = "klaw-fetch", about = "law.go.kr OpenAPI full snapshot collector (Rust)")]
struct Cli {
    /// Snapshot output root directory (e.g. snap/2026-12-14)
    #[arg(long)]
    snapshot: PathBuf,

    /// Previous snapshot directory for hardlink/copy reuse of unchanged body XMLs
    #[arg(long)]
    reuse_from: Option<PathBuf>,

    /// law.go.kr OpenAPI base URL
    #[arg(long, default_value = "https://www.law.go.kr/DRF")]
    base_url: String,

    /// law.go.kr OC key (prefer KLAW_OC env var or --oc-file so keys stay out of ps/history)
    #[arg(long)]
    oc: Option<String>,

    /// Path to file containing law.go.kr OC key (never logged)
    #[arg(long)]
    oc_file: Option<PathBuf>,

    /// Global max requests per second (clamped to [1.0, 20.0])
    #[arg(long, default_value_t = 4.0)]
    rps: f64,

    /// Max concurrent HTTP workers (paced by global rate limiter)
    #[arg(long, default_value_t = 4)]
    workers: usize,

    /// Which tier of targets to run
    #[arg(long, value_enum, default_value_t = TierFilter::All)]
    tier: TierFilter,

    /// Comma-separated list of target dir_names (overrides --tier)
    #[arg(long)]
    targets: Option<String>,

    /// Optional max items per target (0 = all). Also caps list pages for fast smoke tests.
    #[arg(long, default_value_t = 0)]
    limit: usize,

    /// Force list-only mode even for body targets
    #[arg(long, default_value_t = false)]
    list_only: bool,

    /// Print selected targets and exit
    #[arg(long, default_value_t = false)]
    dry_run: bool,

    /// Also fetch 국세법령정보시스템 (taxlaw.nts.go.kr) bodies for prec, ntsCgmExpc, moefCgmExpc
    #[arg(long, default_value_t = false)]
    include_nts: bool,

    /// Max requests per second to taxlaw.nts.go.kr (clamped to [0.5, 5.0])
    #[arg(long, default_value_t = 3.0)]
    nts_rps: f64,

    /// Max concurrent workers for taxlaw.nts.go.kr
    #[arg(long, default_value_t = 4)]
    nts_workers: usize,

    /// Circuit breaker: stop NTS requests after N consecutive failures (0 = disable)
    #[arg(long, default_value_t = 30)]
    nts_max_consecutive_fails: usize,

    /// Optional cap on live NTS body requests per target (0 = unlimited)
    #[arg(long, default_value_t = 0)]
    nts_limit: usize,

    /// Optional staging directory with pre-scraped NTS XMLs (hardlinked before fetching)
    #[arg(long)]
    nts_staging: Option<PathBuf>,

    /// taxlaw.nts.go.kr action.do URL (http:// 는 루프백 시험 서버에만 허용)
    #[arg(long, default_value = nts::DEFAULT_ACTION_URL)]
    nts_action_url: String,

    /// law.go.kr precInfoP.do URL for prec -> ntstDcmId redirect lookup (http:// 는 루프백만 허용)
    #[arg(long, default_value = nts::DEFAULT_LAW_PREC_URL)]
    nts_law_prec_url: String,
}

fn resolve_oc(
    oc_arg: Option<&str>,
    oc_file: Option<&PathBuf>,
    klaw_oc_env: Option<&str>,
    law_oc_env: Option<&str>,
) -> Result<String> {
    if let Some(v) = oc_arg {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    if let Some(p) = oc_file {
        let s = std::fs::read_to_string(p)
            .with_context(|| format!("failed to read --oc-file {}", p.display()))?;
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    for env_val in [klaw_oc_env, law_oc_env].into_iter().flatten() {
        let trimmed = env_val.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    Err(anyhow!(
        "provide --oc, --oc-file, KLAW_OC, or LAW_OC environment variable"
    ))
}

fn read_oc(oc_arg: Option<&str>, oc_file: Option<&PathBuf>) -> Result<String> {
    let klaw_oc = std::env::var("KLAW_OC").ok();
    let law_oc = std::env::var("LAW_OC").ok();
    resolve_oc(oc_arg, oc_file, klaw_oc.as_deref(), law_oc.as_deref())
}

fn select_targets(cli: &Cli) -> Result<Vec<&'static TargetSpec>> {
    if let Some(spec_str) = &cli.targets {
        let mut out: Vec<&'static TargetSpec> = Vec::new();
        for raw in spec_str.split(',') {
            let name = raw.trim();
            if name.is_empty() {
                continue;
            }
            let t = find_target(name).ok_or_else(|| anyhow!("unknown target: {name}"))?;
            if out.iter().any(|x| x.dir_name == t.dir_name) {
                // 같은 타깃을 두 번 돌리면 status 를 덮어쓰고 요청만 두 배가 된다 (#767).
                eprintln!("WARN: duplicate target '{}' in --targets is run once", t.dir_name);
                continue;
            }
            out.push(t);
        }
        return Ok(out);
    }
    Ok(TARGETS
        .iter()
        .filter(|t| {
            !DEFERRED_TARGETS.contains(&t.dir_name)
                && match cli.tier {
                    TierFilter::Existing => t.tier == Tier::Existing,
                    TierFilter::Core => t.tier == Tier::Core,
                    TierFilter::Bulk => t.tier == Tier::Bulk,
                    TierFilter::All => true,
                }
        })
        .collect())
}

/// 파생 타깃은 원본보다 뒤에 둔다. `--targets lsRlt,law` 처럼 순서가 뒤집히면 낡거나 없는
/// 원본 catalog 를 읽게 된다 (#767).
fn order_targets(specs: Vec<&'static TargetSpec>) -> Vec<&'static TargetSpec> {
    let mut pending: Vec<&'static TargetSpec> = specs;
    let mut ordered: Vec<&'static TargetSpec> = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let mut moved = false;
        let mut i = 0;
        while i < pending.len() {
            let dep = match pending[i].mode {
                TargetMode::DerivedBody { source_dir, .. } => Some(source_dir),
                _ => pending[i].reuse_list_from,
            };
            // 원본이 아직 대기 중이면(이번 실행에서 뒤에 있으면) 미룬다.
            if dep.is_some_and(|d| pending.iter().any(|s| s.dir_name == d)) {
                i += 1;
            } else {
                ordered.push(pending.remove(i));
                moved = true;
            }
        }
        if !moved {
            // 원본이 선택되지 않은 파생 타깃은 그대로 둔다(스냅샷에 원본 catalog 가 있어야 한다).
            ordered.extend(pending.drain(..));
            break;
        }
    }
    ordered
}

/// `--include-nts` 없이 NTS 연동 타깃을 고를 때 모드별로 실제 종료 상태가 다르다 (#14, #118):
/// - `NtsMode::PrecFallback` (`prec`): 국세법령정보시스템 출처 본문이 `skipped_source` 로
///   건너뛰어져 타깃이 `incomplete` 로 끝난다 (2026-12-31 스냅샷에서 51,033건 누락).
/// - `NtsMode::CgmExpcBody` (`moefCgmExpc`, `ntsCgmExpc`): 기본 모드가 `TargetMode::ListOnly` 라
///   본문 수집 없이 목록 전용(`done_list_only`, `skipped_source` 없음)으로 끝난다.
///
/// 래퍼는 기본으로 `--include-nts` 를 붙이지만 바이너리 직접 실행은 기본값이 꺼져 있으므로,
/// 수집 시작 전에 모드별 실제 결과를 정확히 구분해 경고한다. 목록만 받는 실행(`--list-only`)과
/// 이미 `--include-nts` 를 켠 실행은 경고하지 않는다.
#[derive(Debug, Default, PartialEq, Eq)]
struct MissingIncludeNtsTargets {
    prec_fallback: Vec<&'static str>,
    cgm_expc_body: Vec<&'static str>,
}

impl MissingIncludeNtsTargets {
    fn is_empty(&self) -> bool {
        self.prec_fallback.is_empty() && self.cgm_expc_body.is_empty()
    }
}

fn nts_targets_without_include_nts(
    cli: &Cli,
    selected: &[&'static TargetSpec],
) -> MissingIncludeNtsTargets {
    if cli.include_nts || cli.list_only {
        return MissingIncludeNtsTargets::default();
    }
    let mut out = MissingIncludeNtsTargets::default();
    for t in selected {
        match t.nts_mode {
            NtsMode::None => {}
            NtsMode::PrecFallback => out.prec_fallback.push(t.dir_name),
            NtsMode::CgmExpcBody { .. } => out.cgm_expc_body.push(t.dir_name),
        }
    }
    out
}

fn format_missing_include_nts_warning(
    cli: &Cli,
    selected: &[&'static TargetSpec],
) -> Option<String> {
    let missing = nts_targets_without_include_nts(cli, selected);
    if missing.is_empty() {
        return None;
    }
    let mut clauses = Vec::new();
    if !missing.prec_fallback.is_empty() {
        clauses.push(format!(
            "국세법령정보시스템 bodies for {} will be skipped (skipped_source) and those targets will end incomplete",
            missing.prec_fallback.join(",")
        ));
    }
    if !missing.cgm_expc_body.is_empty() {
        clauses.push(format!(
            "NTS bodies for {} will not be collected and those targets will finish list-only (done_list_only, no skipped_source)",
            missing.cgm_expc_body.join(",")
        ));
    }
    Some(format!(
        "WARN: --include-nts is off; {}. Pass --include-nts (the fetch wrapper enables it by default) to collect them.",
        clauses.join("; ")
    ))
}

/// `--base-url` 은 API 루트여야 한다. 쿼리·조각·자격 증명이 붙으면 URL 조립이 어긋나고,
/// 평문 http 는 인증키를 그대로 흘린다 (#767). 파싱 실패 시에도 원문을 싣지 않아 userinfo 노출을 막는다.
fn validate_base_url(raw: &str) -> Result<String> {
    let parsed = Url::parse(raw)
        .map_err(|e| anyhow!("--base-url is not a valid URL (raw input omitted): {e}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(anyhow!(
            "--base-url must not carry credentials (userinfo); pass the key with --oc-file or KLAW_OC"
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(anyhow!(
            "--base-url must be the API root without a query or fragment (e.g. https://www.law.go.kr/DRF)"
        ));
    }
    match parsed.scheme() {
        "https" => {}
        "http" => {
            // `host_str` 는 IPv6 를 `[::1]` 로 돌려주므로 문자열 대조로는 루프백을 놓친다.
            // 파싱된 호스트로 판정해 127.0.0.0/8·::1·localhost 만 허용한다 (#814).
            let loopback = match parsed.host() {
                Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                None => false,
            };
            if !loopback {
                return Err(anyhow!(
                    "--base-url http:// would send the API key in clear text; use https (http is allowed only for loopback test servers)"
                ));
            }
        }
        other => return Err(anyhow!("unsupported --base-url scheme '{other}': use https")),
    }
    Ok(raw.trim_end_matches('/').to_string())
}

const MAX_WORKERS: usize = 512;

/// 인자 경계 검사. 요청을 하나라도 보내기 전에 거부한다 (#767).
#[derive(Debug, Clone)]
struct ValidatedUrls {
    base_url: String,
    nts_endpoints: nts::NtsEndpointConfig,
}

fn validate_args(cli: &Cli) -> Result<ValidatedUrls> {
    if !cli.rps.is_finite() {
        return Err(anyhow!("--rps must be a finite number, got {}", cli.rps));
    }
    if !cli.nts_rps.is_finite() {
        return Err(anyhow!(
            "--nts-rps must be a finite number, got {}",
            cli.nts_rps
        ));
    }
    if cli.rps <= 0.0 {
        return Err(anyhow!("--rps must be > 0, got {}", cli.rps));
    }
    if cli.nts_rps <= 0.0 {
        return Err(anyhow!("--nts-rps must be > 0, got {}", cli.nts_rps));
    }
    for (flag, value) in [("--workers", cli.workers), ("--nts-workers", cli.nts_workers)] {
        if value == 0 {
            return Err(anyhow!("{flag} must be at least 1"));
        }
        if value > MAX_WORKERS {
            return Err(anyhow!(
                "{flag} {value} exceeds the supported maximum of {MAX_WORKERS}"
            ));
        }
    }
    if let Some(p) = &cli.reuse_from {
        if !p.is_dir() {
            return Err(anyhow!(
                "--reuse-from {} is not a directory; an unknown snapshot would silently fall back to a full re-fetch",
                p.display()
            ));
        }
    }
    if let Some(p) = &cli.nts_staging {
        if !p.is_dir() {
            return Err(anyhow!(
                "--nts-staging {} is not a directory; staged bodies would be silently ignored",
                p.display()
            ));
        }
    }
    let base_url = validate_base_url(&cli.base_url)?;
    let action_url = nts::validate_nts_endpoint_url("--nts-action-url", &cli.nts_action_url)?;
    let law_prec_url = nts::validate_nts_endpoint_url("--nts-law-prec-url", &cli.nts_law_prec_url)?;
    Ok(ValidatedUrls {
        base_url,
        nts_endpoints: nts::NtsEndpointConfig { action_url, law_prec_url },
    })
}

/// 자동화가 exit 코드만 보므로, 중단·타깃 실패는 성공(0)으로 끝나지 않는다 (#767).
fn final_exit_code(target_errors: usize, interrupted: bool) -> i32 {
    if target_errors > 0 {
        1
    } else if interrupted {
        130
    } else {
        0
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let selected = order_targets(select_targets(&cli)?);
    if selected.is_empty() {
        return Err(anyhow!("no targets selected"));
    }
    let validated_urls = validate_args(&cli)?;
    if let Some(warn) = format_missing_include_nts_warning(&cli, &selected) {
        eprintln!("{warn}");
    }
    fetcher::mark_run_started();

    if cli.dry_run {
        println!("Selected {} targets:", selected.len());
        for (i, t) in selected.iter().enumerate() {
            println!("  {:2}. {:20} tier={:?} api_target={}", i + 1, t.dir_name, t.tier, t.api_target);
        }
        return Ok(());
    }

    let oc = read_oc(cli.oc.as_deref(), cli.oc_file.as_ref())?;
    let base_url = validated_urls.base_url;
    let rps = cli.rps.clamp(1.0, 20.0);
    if (rps - cli.rps).abs() > f64::EPSILON {
        eprintln!("WARN: clamped rps={} to {}", cli.rps, rps);
    }

    std::fs::create_dir_all(&cli.snapshot)
        .with_context(|| format!("create snapshot dir {}", cli.snapshot.display()))?;

    let client = Client::builder()
        .user_agent("klaw-law-fetch/1.0")
        .pool_max_idle_per_host(cli.workers.max(16))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .build()?;

    let limiter = Arc::new(RateLimiter::new(rps));
    let status = Arc::new(StatusStore::new(&cli.snapshot));
    let shutdown = Arc::new(AtomicBool::new(false));

    // Graceful shutdown on SIGINT / SIGTERM
    {
        let sd = shutdown.clone();
        tokio::spawn(async move {
            #[cfg(unix)]
            {
                let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("install SIGTERM handler");
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            #[cfg(not(unix))]
            {
                let _ = tokio::signal::ctrl_c().await;
            }
            eprintln!("\n[signal] shutdown requested; finishing in-flight requests cleanly...");
            sd.store(true, Ordering::Relaxed);
        });
    }

    let cfg = FetchConfig {
        oc,
        base_url,
        snapshot: cli.snapshot.clone(),
        reuse_from: cli.reuse_from.clone(),
        rps,
        workers: cli.workers.max(1),
        limit: cli.limit,
        list_only_override: cli.list_only,
        include_nts: cli.include_nts,
        nts_rps: cli.nts_rps.clamp(0.5, 5.0),
        nts_workers: cli.nts_workers.max(1),
        nts_max_consecutive_fails: cli.nts_max_consecutive_fails,
        nts_limit: cli.nts_limit,
        nts_staging: cli.nts_staging.clone(),
        nts_endpoints: validated_urls.nts_endpoints,
    };

    println!(
        "=== klaw-fetch started at {} | snap={} | targets={} | rps={} | workers={} ===",
        Local::now().to_rfc3339(),
        cfg.snapshot.display(),
        selected.len(),
        cfg.rps,
        cfg.workers
    );

    let mut target_errors = 0usize;
    for (idx, spec) in selected.iter().enumerate() {
        if shutdown.load(Ordering::Relaxed) {
            println!("[stop] interrupted before target {}", spec.dir_name);
            break;
        }
        println!(
            "\n--- [{}/{}] {} (tier={:?}, api_target={}) ---",
            idx + 1,
            selected.len(),
            spec.dir_name,
            spec.tier,
            spec.api_target
        );
        if let Err(e) = run_target(&client, &limiter, &status, &cfg, spec, &shutdown).await {
            if let Some(te) = e.downcast_ref::<TargetRunError>() {
                if te.pure_interrupt {
                    eprintln!("[stop] target={} interrupted: {}", spec.dir_name, te.message);
                } else {
                    target_errors += 1;
                    eprintln!("[ERROR] target={} failed: {}", spec.dir_name, te.message);
                }
                if !te.status_recorded {
                    let phase = if te.pure_interrupt { "interrupted" } else { "error" };
                    status
                        .update(
                            spec.dir_name,
                            serde_json::json!({
                                "phase": phase,
                                "interrupted": te.pure_interrupt,
                                "error": te.message,
                            }),
                        )
                        .await
                        .unwrap_or_else(|err| eprintln!("[status] update failed: {err}"));
                }
            } else {
                target_errors += 1;
                eprintln!("[ERROR] target={} failed: {}", spec.dir_name, e);
                status
                    .update(
                        spec.dir_name,
                        serde_json::json!({
                            "phase": "error",
                            "error": e.to_string(),
                        }),
                    )
                    .await
                    .unwrap_or_else(|err| eprintln!("[status] update failed: {err}"));
            }
        }
    }

    println!(
        "=== klaw-fetch finished at {} | target_errors={} ===",
        Local::now().to_rfc3339(),
        target_errors
    );
    let code = final_exit_code(target_errors, shutdown.load(Ordering::Relaxed));
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cli_from(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("cli parses")
    }

    #[test]
    fn warns_when_nts_targets_selected_without_include_nts() {
        // #14, #118 validNB1: --include-nts 누락 시작 경고는 NtsMode 별로 실제 종료 상태를
        // 정확히 구분해야 한다 — PrecFallback(prec)만 skipped_source / incomplete 이고,
        // CgmExpcBody(moefCgmExpc, ntsCgmExpc)는 본문 미수집 목록 전용(done_list_only,
        // no skipped_source)이다 (INV-10 양성·음성 대조).
        let snap = std::env::temp_dir()
            .join("klaw_nts_warn_snap")
            .to_string_lossy()
            .into_owned();
        let prec = find_target("prec").unwrap();
        let moef = find_target("moefCgmExpc").unwrap();
        let nts_cgm = find_target("ntsCgmExpc").unwrap();
        let law = find_target("law").unwrap();
        let expc = find_target("expc").unwrap();

        // 양성 1 (PrecFallback 단독): skipped_source + incomplete 문구만 나가고 done_list_only 는 없다.
        let cli_prec = cli_from(&["klaw-fetch", "--snapshot", &snap, "--targets", "prec"]);
        assert_eq!(
            nts_targets_without_include_nts(&cli_prec, &[prec]),
            MissingIncludeNtsTargets {
                prec_fallback: vec!["prec"],
                cgm_expc_body: Vec::new(),
            }
        );
        let warn_prec = format_missing_include_nts_warning(&cli_prec, &[prec]).unwrap();
        assert!(
            warn_prec.contains("bodies for prec will be skipped (skipped_source)")
                && warn_prec.contains("end incomplete"),
            "{warn_prec}"
        );
        assert!(!warn_prec.contains("done_list_only"), "{warn_prec}");

        // 양성 2 (CgmExpcBody 단독): 본문 미수집 + done_list_only 문구만 나가고
        // skipped_source 로 건너뛴다거나 incomplete 로 끝난다는 거짓 주장을 하지 않는다.
        let cli_cgm = cli_from(&[
            "klaw-fetch",
            "--snapshot",
            &snap,
            "--targets",
            "moefCgmExpc,ntsCgmExpc",
        ]);
        assert_eq!(
            nts_targets_without_include_nts(&cli_cgm, &[moef, nts_cgm]),
            MissingIncludeNtsTargets {
                prec_fallback: Vec::new(),
                cgm_expc_body: vec!["moefCgmExpc", "ntsCgmExpc"],
            }
        );
        let warn_cgm = format_missing_include_nts_warning(&cli_cgm, &[moef, nts_cgm]).unwrap();
        assert!(
            warn_cgm.contains("NTS bodies for moefCgmExpc,ntsCgmExpc will not be collected")
                && warn_cgm.contains("done_list_only, no skipped_source"),
            "{warn_cgm}"
        );
        assert!(
            !warn_cgm.contains("will be skipped (skipped_source)")
                && !warn_cgm.contains("end incomplete"),
            "{warn_cgm}"
        );

        // 양성 3 (혼합 선택 — 기본 전체 티어 선택 포함): 두 절이 세미콜론으로 분리돼 각각 정확히 기술된다.
        let cli_all = cli_from(&["klaw-fetch", "--snapshot", &snap]);
        let selected_all = order_targets(select_targets(&cli_all).unwrap());
        assert_eq!(
            nts_targets_without_include_nts(&cli_all, &selected_all),
            MissingIncludeNtsTargets {
                prec_fallback: vec!["prec"],
                cgm_expc_body: vec!["moefCgmExpc", "ntsCgmExpc"],
            }
        );
        let warn_all = format_missing_include_nts_warning(&cli_all, &selected_all).unwrap();
        assert!(
            warn_all.contains("bodies for prec will be skipped (skipped_source) and those targets will end incomplete; NTS bodies for moefCgmExpc,ntsCgmExpc will not be collected and those targets will finish list-only (done_list_only, no skipped_source)"),
            "{warn_all}"
        );

        // 음성 1 (비-NTS 타깃): 경고 없음.
        assert!(nts_targets_without_include_nts(&cli_prec, &[law, expc]).is_empty());
        assert_eq!(format_missing_include_nts_warning(&cli_prec, &[law, expc]), None);

        // 음성 2 (--include-nts 활성): PrecFallback·CgmExpcBody 모두 경고 없음.
        let cli_with_nts = cli_from(&[
            "klaw-fetch",
            "--snapshot",
            &snap,
            "--targets",
            "prec,moefCgmExpc,ntsCgmExpc",
            "--include-nts",
        ]);
        assert!(nts_targets_without_include_nts(&cli_with_nts, &[prec, moef, nts_cgm]).is_empty());
        assert_eq!(
            format_missing_include_nts_warning(&cli_with_nts, &[prec, moef, nts_cgm]),
            None
        );

        // 음성 3 (--list-only 활성): PrecFallback·CgmExpcBody 모두 경고 없음.
        let cli_list_only = cli_from(&[
            "klaw-fetch",
            "--snapshot",
            &snap,
            "--targets",
            "prec,moefCgmExpc,ntsCgmExpc",
            "--list-only",
        ]);
        assert!(nts_targets_without_include_nts(&cli_list_only, &[prec, moef, nts_cgm]).is_empty());
        assert_eq!(
            format_missing_include_nts_warning(&cli_list_only, &[prec, moef, nts_cgm]),
            None
        );
    }

    #[test]
    fn rejects_non_finite_rps_and_out_of_range_workers() {
        let dir = std::env::temp_dir();
        let snap = dir.join("klaw_767_cli_snap").to_string_lossy().into_owned();

        let cli = cli_from(&["klaw-fetch", "--snapshot", &snap, "--rps", "NaN"]);
        assert!(validate_args(&cli).unwrap_err().to_string().contains("--rps"));

        let cli = cli_from(&["klaw-fetch", "--snapshot", &snap, "--nts-rps", "inf"]);
        assert!(validate_args(&cli)
            .unwrap_err()
            .to_string()
            .contains("--nts-rps"));

        let cli = cli_from(&["klaw-fetch", "--snapshot", &snap, "--workers", "0"]);
        assert!(validate_args(&cli)
            .unwrap_err()
            .to_string()
            .contains("--workers"));

        let cli = cli_from(&[
            "klaw-fetch",
            "--snapshot",
            &snap,
            "--workers",
            "100000",
        ]);
        assert!(validate_args(&cli)
            .unwrap_err()
            .to_string()
            .contains("maximum"));

        let cli = cli_from(&["klaw-fetch", "--snapshot", &snap]);
        validate_args(&cli).unwrap();
    }

    #[test]
    fn rejects_missing_reuse_and_staging_paths() {
        let snap = std::env::temp_dir()
            .join("klaw_767_cli_snap2")
            .to_string_lossy()
            .into_owned();
        let cli = cli_from(&[
            "klaw-fetch",
            "--snapshot",
            &snap,
            "--reuse-from",
            "/nonexistent/klaw-767-snapshot",
        ]);
        assert!(validate_args(&cli)
            .unwrap_err()
            .to_string()
            .contains("--reuse-from"));

        let cli = cli_from(&[
            "klaw-fetch",
            "--snapshot",
            &snap,
            "--nts-staging",
            "/nonexistent/klaw-767-staging",
        ]);
        assert!(validate_args(&cli)
            .unwrap_err()
            .to_string()
            .contains("--nts-staging"));
    }

    #[test]
    fn validates_base_url_shape_and_scheme() {
        assert_eq!(
            validate_base_url("https://www.law.go.kr/DRF/").unwrap(),
            "https://www.law.go.kr/DRF"
        );
        assert!(validate_base_url("https://www.law.go.kr/DRF?x=1").is_err());
        assert!(validate_base_url("https://www.law.go.kr/DRF#frag").is_err());
        assert!(validate_base_url("https://user:pw@example.test/DRF").is_err());
        assert!(validate_base_url("https://:only_pw@example.test/DRF").is_err());
        assert!(validate_base_url("http://example.test/DRF").is_err());
        assert!(validate_base_url("http://localhost.evil.test/DRF").is_err());
        assert!(validate_base_url("http://evil-localhost/DRF").is_err());
        assert!(validate_base_url("http://127.0.0.1:8080/DRF").is_ok());
        assert!(validate_base_url("http://127.0.0.2:8080/DRF").is_ok());
        assert!(validate_base_url("http://[::1]:8080/DRF").is_ok());
        assert!(validate_base_url("http://localhost:8080/DRF").is_ok());
        assert!(validate_base_url("http://[2001:db8::1]/DRF").is_err());
        assert!(validate_base_url("http://10.0.0.1/DRF").is_err());
        assert!(validate_base_url("ftp://example.test/DRF").is_err());
        assert!(validate_base_url("not a url").is_err());
        let bad_err = validate_base_url("https://user:base_canary_pw@host:99999/DRF")
            .unwrap_err()
            .to_string();
        assert!(
            !bad_err.contains("base_canary_pw") && !bad_err.contains("user:"),
            "base_url parse error leaked credentials: {bad_err}"
        );
    }

    #[test]
    fn default_selection_excludes_deferred_targets_but_explicit_targets_allows_them() {
        let snap = std::env::temp_dir()
            .join("klaw_41_deferred_snap")
            .to_string_lossy()
            .into_owned();

        for tier in ["all", "core", "bulk"] {
            let cli = cli_from(&["klaw-fetch", "--snapshot", &snap, "--tier", tier]);
            let selected = select_targets(&cli).unwrap();
            let names: Vec<&str> = selected.iter().map(|t| t.dir_name).collect();
            for deferred in DEFERRED_TARGETS {
                assert!(
                    !names.contains(deferred),
                    "--tier {tier} must exclude deferred target {deferred}"
                );
            }
            if tier == "all" {
                assert_eq!(selected.len(), TARGETS.len() - DEFERRED_TARGETS.len());
            }
        }

        // `elaw` is not deferred and stays in the default selection.
        let cli = cli_from(&["klaw-fetch", "--snapshot", &snap]);
        let names: Vec<&str> = select_targets(&cli)
            .unwrap()
            .iter()
            .map(|t| t.dir_name)
            .collect();
        assert!(names.contains(&"elaw"));
        assert!(!names.contains(&"eflaw_upcoming"));

        // Explicit --targets can still select deferred targets (M3 reload path).
        let cli = cli_from(&[
            "klaw-fetch",
            "--snapshot",
            &snap,
            "--targets",
            "eflaw_upcoming,eflaw_current,lstrmRltJo",
        ]);
        let names: Vec<&str> = select_targets(&cli)
            .unwrap()
            .iter()
            .map(|t| t.dir_name)
            .collect();
        for deferred in DEFERRED_TARGETS {
            assert!(
                names.contains(deferred),
                "explicit --targets must allow deferred target {deferred}"
            );
        }
    }

    #[test]
    fn duplicate_targets_run_once_and_derived_targets_come_after_sources() {
        let snap = std::env::temp_dir()
            .join("klaw_767_cli_snap3")
            .to_string_lossy()
            .into_owned();
        let cli = cli_from(&[
            "klaw-fetch",
            "--snapshot",
            &snap,
            "--targets",
            "law,law,prec",
        ]);
        let selected = select_targets(&cli).unwrap();
        assert_eq!(
            selected.iter().map(|t| t.dir_name).collect::<Vec<_>>(),
            vec!["law", "prec"]
        );

        let cli = cli_from(&[
            "klaw-fetch",
            "--snapshot",
            &snap,
            "--targets",
            "lsRlt,law",
        ]);
        let ordered = order_targets(select_targets(&cli).unwrap());
        let names: Vec<&str> = ordered.iter().map(|t| t.dir_name).collect();
        assert_eq!(names, vec!["law", "lsRlt"]);

        // `reuse_list_from` 의존 타깃(`thdCmp_deleg` -> `thdCmp_cite`)도 원본 뒤로 정렬한다 (#767).
        let cli = cli_from(&[
            "klaw-fetch",
            "--snapshot",
            &snap,
            "--targets",
            "thdCmp_deleg,thdCmp_cite",
        ]);
        let ordered = order_targets(select_targets(&cli).unwrap());
        let names: Vec<&str> = ordered.iter().map(|t| t.dir_name).collect();
        assert_eq!(names, vec!["thdCmp_cite", "thdCmp_deleg"]);

        // 원본이 선택되지 않은 파생 타깃은 순서를 바꾸지 않는다.
        let cli = cli_from(&["klaw-fetch", "--snapshot", &snap, "--targets", "lsRlt"]);
        let ordered = order_targets(select_targets(&cli).unwrap());
        assert_eq!(ordered.len(), 1);
    }

    #[test]
    fn exit_code_is_non_zero_on_failure_or_interrupt() {
        assert_eq!(final_exit_code(0, false), 0);
        assert_eq!(final_exit_code(1, false), 1);
        assert_eq!(final_exit_code(0, true), 130);
        assert_eq!(final_exit_code(2, true), 1);
    }

    #[test]
    fn oc_precedence_prefers_cli_then_file_then_klaw_then_law() {
        assert_eq!(
            resolve_oc(Some("cli"), None, Some("klaw"), Some("law")).unwrap(),
            "cli"
        );
        assert_eq!(
            resolve_oc(Some("  "), None, Some("klaw"), Some("law")).unwrap(),
            "klaw"
        );
        assert_eq!(
            resolve_oc(None, None, Some(""), Some("law")).unwrap(),
            "law"
        );
        assert!(resolve_oc(None, None, None, None).is_err());
    }

    #[test]
    fn validate_args_enforces_nts_endpoint_url_symmetry_61() {
        let snap = std::env::temp_dir().join("klaw_61_cli_snap").to_string_lossy().into_owned();
        for ok_url in [
            nts::DEFAULT_ACTION_URL,
            nts::DEFAULT_LAW_PREC_URL,
            "http://127.0.0.1:18080/action.do",
            "http://127.255.0.1:18080/action.do",
            "http://[::1]:18080/precInfoP.do",
            "http://localhost:18080/action.do",
        ] {
            for flag in ["--nts-action-url", "--nts-law-prec-url"] {
                let cli = cli_from(&["klaw-fetch", "--snapshot", &snap, "--base-url", "https://www.law.go.kr/DRF/", flag, ok_url]);
                let v = validate_args(&cli).unwrap_or_else(|e| panic!("{flag}={ok_url}: {e}"));
                assert_eq!(v.base_url, "https://www.law.go.kr/DRF");
                if flag == "--nts-action-url" {
                    assert_eq!(v.nts_endpoints.action_url, ok_url);
                    assert_eq!(v.nts_endpoints.law_prec_url, nts::DEFAULT_LAW_PREC_URL);
                } else {
                    assert_eq!(v.nts_endpoints.law_prec_url, ok_url);
                    assert_eq!(v.nts_endpoints.action_url, nts::DEFAULT_ACTION_URL);
                }
            }
        }
        let c1 = format!("https://user:secret_pw@taxlaw.nts.go.kr/action.do");
        let c2 = format!("https://user@taxlaw.nts.go.kr/action.do");
        let c3 = format!("https://:only_pass_token@taxlaw.nts.go.kr/action.do");
        let m1 = format!("https://user:leak_canary_alpha@host:99999/action.do");
        let m2 = format!("https://:leak_canary_beta@host:99999/action.do");
        let m3 = format!("http://admin:leak_canary_gamma@[::1:bad/action.do");
        for bad_url in [
            "http://example.test/action.do",
            "http://localhost.evil.test/action.do",
            "http://evil-localhost/action.do",
            "http://127.0.0.1.evil.test/action.do",
            "http://203.0.113.1/action.do",
            "http://0.0.0.0/action.do",
            "http://[2001:db8::1]/action.do",
            "http://[::ffff:127.0.0.1]/action.do",
            "https://taxlaw.nts.go.kr/action.do?x=1",
            "https://taxlaw.nts.go.kr/action.do?",
            "https://taxlaw.nts.go.kr/action.do#frag",
            c1.as_str(), c2.as_str(), c3.as_str(),
            "ftp://taxlaw.nts.go.kr/action.do", "not a url", "",
            m1.as_str(), m2.as_str(), m3.as_str(),
        ] {
            for flag in ["--nts-action-url", "--nts-law-prec-url"] {
                let cli = cli_from(&["klaw-fetch", "--snapshot", &snap, flag, bad_url]);
                let err = validate_args(&cli).expect_err(bad_url).to_string();
                assert!(err.contains(flag), "{err}");
                for c in ["secret_pw", "only_pass_token", "leak_canary_alpha", "leak_canary_beta", "leak_canary_gamma", "admin:", "user:"] {
                    assert!(!err.contains(c), "leaked {c}: {err}");
                }
            }
        }
    }
}
