//! 국세법령정보시스템 (taxlaw.nts.go.kr) 판례·법령해석 본문 수집기 (#349, #366).
//!
//! 사용 예:
//!   klaw-fetch-nts batch --catalog snap/2026-12-14/prec/catalog.jsonl --staging snap/2026-12-14/prec/body
//!   klaw-fetch-nts batch-cgm --catalog snap/2026-12-14/ntsCgmExpc/catalog.jsonl --staging snap/2026-12-14/ntsCgmExpc/body --org-code 1210000 --org-name 국세청
//!   klaw-fetch-nts scrape 613735
//!   klaw-fetch-nts scrape-cgm 010000000000053861

mod fsutil;
mod nts;
mod rate;

use anyhow::{anyhow, Result};
use chrono::Local;
use clap::{Parser, Subcommand};
use fsutil::{is_safe_serial, safe_body_path};
use nts::{
    extract_dcm_id, is_valid_nts_xml, load_prec_evt_map_from_list_dir, make_nts_client,
    scrape_cgm_expc_one, scrape_prec_one, write_xml_atomic, CgmMeta, EvtInfo, NtsEndpointConfig,
    RETRY_BACKOFF_SECS, SOURCE_NTS, STATUS_EMPTY, STATUS_NO_DCM_ID, STATUS_OK,
};
use rate::RateLimiter;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

#[derive(Debug, Parser)]
#[command(name = "klaw-fetch-nts", about = "국세법령정보시스템 판례·법령해석 본문 수집기 (Rust)")]
struct Cli {
    /// taxlaw.nts.go.kr action.do URL (http:// 는 루프백 시험 서버에만 허용)
    #[arg(long, global = true, default_value = nts::DEFAULT_ACTION_URL)]
    nts_action_url: String,

    /// law.go.kr precInfoP.do URL for prec -> ntstDcmId redirect lookup (http:// 는 루프백만 허용)
    #[arg(long, global = true, default_value = nts::DEFAULT_LAW_PREC_URL)]
    nts_law_prec_url: String,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// prec/catalog.jsonl 에서 국세법령정보시스템 판례 본문을 일괄 수집
    Batch {
        #[arg(long)]
        catalog: PathBuf,
        #[arg(long)]
        staging: PathBuf,
        #[arg(long)]
        evt_map: Option<PathBuf>,
        #[arg(long, default_value_t = 3.0)]
        rps: f64,
        #[arg(long, default_value_t = 16)]
        workers: usize,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long, default_value_t = 30)]
        max_consecutive_fails: usize,
    },
    /// ntsCgmExpc / moefCgmExpc catalog.jsonl 에서 국세법령정보시스템 법령해석 본문을 일괄 수집
    BatchCgm {
        #[arg(long)]
        catalog: PathBuf,
        #[arg(long)]
        staging: PathBuf,
        /// list/page_*.xml 디렉터리 (생략 시 catalog 상위 폴더의 list/ 자동 탐색)
        #[arg(long)]
        list_dir: Option<PathBuf>,
        #[arg(long, default_value = "1210000")]
        org_code: String,
        #[arg(long, default_value = "국세청")]
        org_name: String,
        #[arg(long, default_value_t = 3.0)]
        rps: f64,
        #[arg(long, default_value_t = 4)]
        workers: usize,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long, default_value_t = 30)]
        max_consecutive_fails: usize,
    },
    /// 단건 또는 지정 일련번호 판례 시험 수집
    Scrape {
        serials: Vec<String>,
        #[arg(long, default_value_t = 1.0)]
        rps: f64,
    },
    /// 단건 또는 지정 ntstDcmId 법령해석 시험 수집
    ScrapeCgm {
        dcm_ids: Vec<String>,
        #[arg(long, default_value = "1210000")]
        org_code: String,
        #[arg(long, default_value = "국세청")]
        org_name: String,
        #[arg(long, default_value_t = 1.0)]
        rps: f64,
    },
}

fn log_line(msg: &str) {
    println!("{} {msg}", Local::now().format("%H:%M:%S"));
}

/// 동시 작업 수 상한. clap 기본값 밖의 값(0·거대한 수)은 Semaphore 상한에서 패닉한다 (#767).
const MAX_WORKERS: usize = 512;

fn check_workers(flag: &str, n: usize) -> Result<()> {
    if n == 0 {
        return Err(anyhow!("{flag} must be at least 1"));
    }
    if n > MAX_WORKERS {
        return Err(anyhow!(
            "{flag} {n} exceeds the supported maximum of {MAX_WORKERS}"
        ));
    }
    Ok(())
}

/// 수집 속도는 유한한 양수만 받는다. 0·NaN 은 속도 제한기에서 패닉한다 (#767).
fn check_rps(flag: &str, rps: f64) -> Result<()> {
    if !rps.is_finite() || rps <= 0.0 {
        return Err(anyhow!("{flag} must be a finite number > 0, got {rps}"));
    }
    Ok(())
}

/// NTS 엔드포인트 URL 경계 검사 (#14).
/// 쿼리·조각·자격 증명이 붙은 주소는 요청 조립을 깨거나 민감 정보를 노출하므로 거부하고,
/// 평문 `http://` 는 루프백(`localhost`, `127.0.0.0/8`, `::1`) 시험 서버에만 허용한다.
/// 파싱 실패 오류 메시지에도 원문 URL을 싣지 않아 userinfo(비밀번호 등)가 평문으로 노출되지 않게 한다.
fn validate_nts_endpoint_url(flag: &str, raw: &str) -> Result<String> {
    let parsed = url::Url::parse(raw)
        .map_err(|e| anyhow!("{flag} is not a valid URL (raw input omitted): {e}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(anyhow!("{flag} must not carry credentials (userinfo)"));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(anyhow!("{flag} must not carry a query or fragment"));
    }
    match parsed.scheme() {
        "https" => {}
        "http" => {
            let loopback = match parsed.host() {
                Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                None => false,
            };
            if !loopback {
                return Err(anyhow!(
                    "{flag} http:// is allowed only for loopback test servers; use https"
                ));
            }
        }
        other => return Err(anyhow!("unsupported {flag} scheme '{other}': use https")),
    }
    Ok(raw.to_string())
}

/// catalog 의 serial 을 staging 하위 파일 경로로 조립한다. `../../evil` 같은 값은 거부한다 (#767).
fn staging_xml_path(staging: &Path, serial: &str) -> Result<PathBuf> {
    safe_body_path(staging, serial)
}

#[derive(Clone)]
struct CgmTargetItem {
    serial: String,
    dcm_id: String,
    meta: CgmMeta,
}

fn load_cgm_items(
    catalog: &Path,
    list_dir: Option<&Path>,
    staging: &Path,
    default_org_code: &str,
    default_org_name: &str,
) -> Result<Vec<CgmTargetItem>> {
    // Build serial -> detail_link map from list XMLs if catalog.jsonl lacks detail_link
    let mut link_map: HashMap<String, String> = HashMap::new();
    let auto_list = list_dir
        .map(PathBuf::from)
        .or_else(|| catalog.parent().map(|p| p.join("list")));
    if let Some(ld) = auto_list.filter(|p| p.is_dir()) {
        if let Ok(entries) = fs::read_dir(&ld) {
            for ent in entries.flatten() {
                let p = ent.path();
                if p.extension().and_then(|s| s.to_str()) != Some("xml") {
                    continue;
                }
                if let Ok(txt) = fs::read_to_string(&p) {
                    for chunk in txt.split("<cgmExpc").skip(1) {
                        let serial = chunk
                            .split("<법령해석일련번호>")
                            .nth(1)
                            .and_then(|s| s.split("</법령해석일련번호>").next())
                            .map(str::trim)
                            .unwrap_or("");
                        let link = chunk
                            .split("<법령해석상세링크>")
                            .nth(1)
                            .and_then(|s| s.split("</법령해석상세링크>").next())
                            .map(str::trim)
                            .unwrap_or("");
                        if !serial.is_empty() && !link.is_empty() {
                            link_map.insert(serial.to_string(), link.to_string());
                        }
                    }
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut dup = 0usize;
    let f = fs::File::open(catalog)?;
    for line in BufReader::new(f).lines() {
        let ln = line?;
        if ln.trim().is_empty() {
            continue;
        }
        let d: Value = serde_json::from_str(&ln)?;
        let Some(serial) = d.get("serial").and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        }) else {
            continue;
        };
        if !is_safe_serial(&serial) {
            return Err(anyhow!(
                "unsafe serial '{serial}' in {}; refusing to write outside the staging directory",
                catalog.display()
            ));
        }
        let dst = staging_xml_path(staging, &serial)?;
        if is_valid_nts_xml(&dst, "CgmExpcService") {
            continue;
        }
        let link_opt = d
            .get("detail_link")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| link_map.get(&serial).cloned());
        let Some(dcm_id) = link_opt.as_deref().and_then(extract_dcm_id) else {
            // 채택이 확정되기 전에는 serial 을 등록하지 않는다. 링크 없는 첫 행이
            // 뒤의 정상 행까지 스킵시켜 본문이 조용히 누락되면 안 된다.
            continue;
        };
        // 같은 serial 이 다른 메타데이터로 두 번 있으면 두 태스크가 같은 staging 파일을
        // rename 으로 경합해 결과가 비결정적이고 OK 가 두 번 세어진다 (#911).
        if !seen.insert(serial.clone()) {
            dup += 1;
            continue;
        }
        let meta = CgmMeta {
            org_code: d
                .get("org_code")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(default_org_code)
                .to_string(),
            org_name: d
                .get("org_name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(default_org_name)
                .to_string(),
            inq_code: String::new(),
            inq_name: String::new(),
            name: d.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
            kind: d.get("kind").and_then(Value::as_str).unwrap_or("").to_string(),
            eff: d.get("eff").and_then(Value::as_str).unwrap_or("").to_string(),
            data_date: String::new(),
        };
        out.push(CgmTargetItem {
            serial,
            dcm_id,
            meta,
        });
    }
    if dup > 0 {
        log_line(&format!("duplicate serials skipped: {dup}"));
    }
    Ok(out)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = NtsEndpointConfig {
        action_url: validate_nts_endpoint_url("--nts-action-url", &cli.nts_action_url)?,
        law_prec_url: validate_nts_endpoint_url("--nts-law-prec-url", &cli.nts_law_prec_url)?,
    };
    let client = Arc::new(make_nts_client()?);

    match cli.cmd {
        Cmd::Scrape { serials, rps } => {
            check_rps("--rps", rps)?;
            let list = if serials.is_empty() {
                vec!["613735".to_string()]
            } else {
                serials
            };
            let limiter = Arc::new(RateLimiter::new(rps));
            let fetch_client = client.clone();
            let fetch_cfg = cfg.clone();
            let outcome = run_scrape_loop("serial", list, move |s| {
                let client = fetch_client.clone();
                let cfg = fetch_cfg.clone();
                let limiter = limiter.clone();
                async move {
                    let rec = scrape_prec_one(&client, &cfg, &s, None, &limiter).await?;
                    Ok(ScrapeRecordView {
                        summary: format!(
                            "content {} | gist {} | refs {}",
                            rec.content.len(),
                            rec.gist.len(),
                            rec.refs.len()
                        ),
                        status: rec.status,
                        msg: rec.msg,
                        title: rec.title,
                    })
                }
            })
            .await?;
            exit_on_scrape_failure(&outcome);
            Ok(())
        }
        Cmd::ScrapeCgm {
            dcm_ids,
            org_code,
            org_name,
            rps,
        } => {
            check_rps("--rps", rps)?;
            let list = if dcm_ids.is_empty() {
                vec!["010000000000053861".to_string()]
            } else {
                dcm_ids
            };
            let limiter = Arc::new(RateLimiter::new(rps));
            let meta = CgmMeta {
                org_code,
                org_name,
                ..Default::default()
            };
            let fetch_client = client.clone();
            let fetch_cfg = cfg.clone();
            let outcome = run_scrape_loop("dcm_id", list, move |dcm_id| {
                let client = fetch_client.clone();
                let cfg = fetch_cfg.clone();
                let limiter = limiter.clone();
                let meta = meta.clone();
                async move {
                    let rec = scrape_cgm_expc_one(&client, &cfg, &dcm_id, &dcm_id, &meta, &limiter)
                        .await?;
                    Ok(ScrapeRecordView {
                        summary: format!(
                            "reply {} | reason {} | gist {}",
                            rec.reply.len(),
                            rec.reason.len(),
                            rec.gist.len()
                        ),
                        status: rec.status,
                        msg: rec.msg,
                        title: rec.title,
                    })
                }
            })
            .await?;
            exit_on_scrape_failure(&outcome);
            Ok(())
        }
        Cmd::Batch {
            catalog,
            staging,
            evt_map,
            rps,
            workers,
            limit,
            max_consecutive_fails,
        } => {
            check_workers("--workers", workers)?;
            check_rps("--rps", rps)?;
            fs::create_dir_all(&staging)?;
            let _staging_lock = fsutil::lock_exclusive_file_async(staging.join(".nts.lock")).await?;
            let done_path = staging.join("nts_batch.DONE");
            let _ = fs::remove_file(&done_path);

            let mut evt: HashMap<String, EvtInfo> = HashMap::new();
            if let Some(p) = evt_map {
                let f = fs::File::open(&p)?;
                for line in BufReader::new(f).lines() {
                    let ln = line?;
                    if ln.trim().is_empty() {
                        continue;
                    }
                    let d: Value = serde_json::from_str(&ln)?;
                    if let Some(s) = d.get("serial").and_then(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .or_else(|| v.as_i64().map(|n| n.to_string()))
                    }) {
                        evt.insert(
                            s,
                            EvtInfo {
                                kind_name: d
                                    .get("kind_name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                                kind_code: d
                                    .get("kind_code")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string(),
                            },
                        );
                    }
                }
            } else if let Some(auto_list) = catalog.parent().map(|p| p.join("list")).filter(|p| p.is_dir()) {
                evt = load_prec_evt_map_from_list_dir(&auto_list);
            }

            let mut serials = Vec::new();
            let mut seen_serials: HashSet<String> = HashSet::new();
            let mut dup_serials = 0usize;
            {
                let f = fs::File::open(&catalog)?;
                for line in BufReader::new(f).lines() {
                    let ln = line?;
                    if ln.trim().is_empty() {
                        continue;
                    }
                    let d: Value = serde_json::from_str(&ln)?;
                    if d.get("source").and_then(Value::as_str) != Some(SOURCE_NTS) {
                        continue;
                    }
                    let Some(s) = d.get("serial").and_then(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .or_else(|| v.as_i64().map(|n| n.to_string()))
                    }) else {
                        continue;
                    };
                    if !is_safe_serial(&s) {
                        return Err(anyhow!(
                            "unsafe serial '{s}' in {}; refusing to write outside the staging directory",
                            catalog.display()
                        ));
                    }
                    // 중복 serial 은 한 번만 스폰한다(#911). 둘이 같은 staging 경로에 rename 으로
                    // 경합하면 마지막에 끝난 쪽이 비결정적으로 남고 둘 다 OK 로 세어진다.
                    if !seen_serials.insert(s.clone()) {
                        dup_serials += 1;
                        continue;
                    }
                    let out = staging_xml_path(&staging, &s)?;
                    if is_valid_nts_xml(&out, "PrecService") {
                        continue;
                    }
                    serials.push(s);
                }
            }
            if dup_serials > 0 {
                log_line(&format!("duplicate serials skipped: {dup_serials}"));
            }
            if let Some(lim) = limit {
                serials.truncate(lim);
            }
            log_line(&format!("todo={} workers={} rps={}", serials.len(), workers, rps));
            if serials.is_empty() {
                fsutil::atomic_write(&done_path, b"")?;
                return Ok(());
            }

            let limiter = Arc::new(RateLimiter::new(rps));
            let evt = Arc::new(evt);
            let cfg = Arc::new(cfg);
            let sem = Arc::new(Semaphore::new(workers.max(1)));
            let stop = Arc::new(AtomicBool::new(false));
            let ok_cnt = Arc::new(AtomicUsize::new(0));
            let fail_cnt = Arc::new(AtomicUsize::new(0));
            let empty_cnt = Arc::new(AtomicUsize::new(0));
            let done_cnt = Arc::new(AtomicUsize::new(0));
            let consec_fails = Arc::new(AtomicUsize::new(0));
            let prog_file = Arc::new(Mutex::new(
                OpenOptions::new().create(true).append(true).open(staging.join("nts_progress.jsonl"))?,
            ));
            let fail_file = Arc::new(Mutex::new(
                OpenOptions::new().create(true).append(true).open(staging.join("nts_failed.jsonl"))?,
            ));
            let total = serials.len();
            let t0 = Instant::now();

            let mut handles = Vec::with_capacity(total);
            for s in serials {
                let permit = sem.clone().acquire_owned().await?;
                if stop.load(Ordering::Relaxed) {
                    drop(permit);
                    break;
                }
                let client = client.clone();
                let cfg = cfg.clone();
                let limiter = limiter.clone();
                let evt = evt.clone();
                let staging = staging.clone();
                let stop = stop.clone();
                let ok_cnt = ok_cnt.clone();
                let fail_cnt = fail_cnt.clone();
                let empty_cnt = empty_cnt.clone();
                let done_cnt = done_cnt.clone();
                let consec_fails = consec_fails.clone();
                let prog_file = prog_file.clone();
                let fail_file = fail_file.clone();

                handles.push(tokio::spawn(async move {
                    let _permit = permit;
                    let (kind, detail) =
                        run_prec_one_with_retry(&client, &cfg, &s, evt.get(&s), &limiter, &staging, &stop)
                            .await;
                    if kind == "SKIPPED" {
                        return;
                    }
                    let d = done_cnt.fetch_add(1, Ordering::Relaxed) + 1;
                    record_batch_outcome(
                        &s,
                        &kind,
                        &detail,
                        max_consecutive_fails,
                        &stop,
                        &ok_cnt,
                        &fail_cnt,
                        &empty_cnt,
                        &consec_fails,
                        &prog_file,
                        &fail_file,
                        d,
                        total,
                        t0,
                    );
                }));
            }
            join_batch_handles(handles, &fail_cnt).await;
            let stopped = stop.load(Ordering::Relaxed);
            let failed = fail_cnt.load(Ordering::Relaxed);
            log_line(&format!(
                "DONE ok={} fail={} empty={} elapsed={:.0}s stopped={stopped}",
                ok_cnt.load(Ordering::Relaxed),
                failed,
                empty_cnt.load(Ordering::Relaxed),
                t0.elapsed().as_secs_f64()
            ));
            if let Err(code) = finalize_batch_done(&done_path, stopped, failed)? {
                std::process::exit(code);
            }
            Ok(())
        }
        Cmd::BatchCgm {
            catalog,
            staging,
            list_dir,
            org_code,
            org_name,
            rps,
            workers,
            limit,
            max_consecutive_fails,
        } => {
            check_workers("--workers", workers)?;
            check_rps("--rps", rps)?;
            fs::create_dir_all(&staging)?;
            let _staging_lock = fsutil::lock_exclusive_file_async(staging.join(".nts.lock")).await?;
            let done_path = staging.join("nts_batch.DONE");
            let _ = fs::remove_file(&done_path);

            let mut items = load_cgm_items(&catalog, list_dir.as_deref(), &staging, &org_code, &org_name)?;
            if let Some(lim) = limit {
                items.truncate(lim);
            }
            log_line(&format!("todo={} workers={} rps={}", items.len(), workers, rps));
            if items.is_empty() {
                fsutil::atomic_write(&done_path, b"")?;
                return Ok(());
            }

            let limiter = Arc::new(RateLimiter::new(rps));
            let cfg = Arc::new(cfg);
            let sem = Arc::new(Semaphore::new(workers.max(1)));
            let stop = Arc::new(AtomicBool::new(false));
            let ok_cnt = Arc::new(AtomicUsize::new(0));
            let fail_cnt = Arc::new(AtomicUsize::new(0));
            let empty_cnt = Arc::new(AtomicUsize::new(0));
            let done_cnt = Arc::new(AtomicUsize::new(0));
            let consec_fails = Arc::new(AtomicUsize::new(0));
            let prog_file = Arc::new(Mutex::new(
                OpenOptions::new().create(true).append(true).open(staging.join("nts_progress.jsonl"))?,
            ));
            let fail_file = Arc::new(Mutex::new(
                OpenOptions::new().create(true).append(true).open(staging.join("nts_failed.jsonl"))?,
            ));
            let total = items.len();
            let t0 = Instant::now();

            let mut handles = Vec::with_capacity(total);
            for item in items {
                let permit = sem.clone().acquire_owned().await?;
                if stop.load(Ordering::Relaxed) {
                    drop(permit);
                    break;
                }
                let client = client.clone();
                let cfg = cfg.clone();
                let limiter = limiter.clone();
                let staging = staging.clone();
                let stop = stop.clone();
                let ok_cnt = ok_cnt.clone();
                let fail_cnt = fail_cnt.clone();
                let empty_cnt = empty_cnt.clone();
                let done_cnt = done_cnt.clone();
                let consec_fails = consec_fails.clone();
                let prog_file = prog_file.clone();
                let fail_file = fail_file.clone();

                handles.push(tokio::spawn(async move {
                    let _permit = permit;
                    let (kind, detail) = run_cgm_one_with_retry(
                        &client,
                        &cfg,
                        &item.serial,
                        &item.dcm_id,
                        &item.meta,
                        &limiter,
                        &staging,
                        &stop,
                    )
                    .await;
                    if kind == "SKIPPED" {
                        return;
                    }
                    let d = done_cnt.fetch_add(1, Ordering::Relaxed) + 1;
                    record_batch_outcome(
                        &item.serial,
                        &kind,
                        &detail,
                        max_consecutive_fails,
                        &stop,
                        &ok_cnt,
                        &fail_cnt,
                        &empty_cnt,
                        &consec_fails,
                        &prog_file,
                        &fail_file,
                        d,
                        total,
                        t0,
                    );
                }));
            }
            join_batch_handles(handles, &fail_cnt).await;
            let stopped = stop.load(Ordering::Relaxed);
            let failed = fail_cnt.load(Ordering::Relaxed);
            log_line(&format!(
                "DONE ok={} fail={} empty={} elapsed={:.0}s stopped={stopped}",
                ok_cnt.load(Ordering::Relaxed),
                failed,
                empty_cnt.load(Ordering::Relaxed),
                t0.elapsed().as_secs_f64()
            ));
            if let Err(code) = finalize_batch_done(&done_path, stopped, failed)? {
                std::process::exit(code);
            }
            Ok(())
        }
    }
}

/// 배치 태스크를 모두 기다린다. 패닉·취소로 끝난 태스크(JoinError)는 어느 카운터도 올리지
/// 않으므로 실패로 승격한다. 그러지 않으면 수집되지 않은 항목이 있는데도 fail=0 으로
/// DONE 표지가 쓰이고 종료 코드 0 이 된다 (#911).
async fn join_batch_handles(handles: Vec<tokio::task::JoinHandle<()>>, fail_cnt: &AtomicUsize) {
    for h in handles {
        if let Err(e) = h.await {
            fail_cnt.fetch_add(1, Ordering::Relaxed);
            log_line(&format!("task join error (counted as failure): {e}"));
        }
    }
}

/// 단건 수집 레코드의 상태를 계수한다 (#14). `Ok(rec)` 로 돌아와도 `status` 가 `OK` 가
/// 아니면(`API_FAIL`·`EMPTY_CONTENT`·`NO_DCM_ID`·`IDENTITY_MISMATCH`) 실패다. 상태를
/// 보지 않고 성공으로 세면 전건 실패 수집이 `ok=N failed=0`·exit 0 으로 침묵 통과한다(INV-03).
/// `OK` 이면 `true`, 그 밖이면 `false` 를 돌려준다.
fn count_scrape_status(status: &str, ok_cnt: &mut usize, failed: &mut usize) -> bool {
    if status == STATUS_OK {
        *ok_cnt += 1;
        true
    } else {
        *failed += 1;
        false
    }
}

/// 단건 수집 종료 판정 (#767, #14). 실패가 하나라도 있으면 Err(1) 로 비정상 종료 코드를
/// 돌려주고, 모두 `OK` 일 때만 Ok(()) 로 0 종료한다.
fn finish_scrape(ok: usize, failed: usize) -> Result<std::result::Result<(), i32>> {
    log_line(&format!("DONE ok={ok} failed={failed}"));
    if failed > 0 {
        return Ok(Err(1));
    }
    Ok(Ok(()))
}

/// 단건 수집 레코드의 표시·계수에 필요한 부분만 추린 뷰. `scrape`/`scrape-cgm` 두
/// 서브커맨드가 같은 루프(`run_scrape_loop`)를 공유하게 해, 계수 배선이 한곳에만 있게 한다.
struct ScrapeRecordView {
    status: String,
    msg: String,
    summary: String,
    title: String,
}

/// `run_scrape_loop` 결과: 계수와 종료 판정(`Err(code)` 면 그 코드로 종료).
/// 루프가 이 구조체의 `ok_cnt`·`failed` 를 직접 갱신한 뒤 `finish_scrape` 로 넘겨
/// `DONE` 로그와 종료 판정을 확정한다.
struct ScrapeOutcome {
    ok_cnt: usize,
    failed: usize,
    result: std::result::Result<(), i32>,
}

fn exit_on_scrape_failure(outcome: &ScrapeOutcome) {
    if let Err(code) = outcome.result {
        std::process::exit(code);
    }
}

/// 단건 수집 루프 본체 (#14). 레코드 상태 계수·오류 로그·종료 판정을 여기서만 수행하므로,
/// 호출 지점에서 무조건 성공으로 세는 회귀(원래 버그)는 이 루프를 거치는 테스트로 막힌다.
/// `fetch` 가 `Err` 를 돌려줘도(네트워크 오류 등) 실패로 계수한다.
async fn run_scrape_loop<F, Fut>(
    id_label: &str,
    ids: Vec<String>,
    mut fetch: F,
) -> Result<ScrapeOutcome>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<ScrapeRecordView>>,
{
    let mut outcome = ScrapeOutcome {
        ok_cnt: 0,
        failed: 0,
        result: Ok(()),
    };
    for id in ids {
        match fetch(id.clone()).await {
            Ok(rec) => {
                let ok =
                    count_scrape_status(&rec.status, &mut outcome.ok_cnt, &mut outcome.failed);
                println!("== {id_label} {id} {} | {}", rec.status, rec.summary);
                let t: String = rec.title.chars().take(80).collect();
                println!("   title: {t}");
                if !ok {
                    eprintln!("== {id_label} {id} ERROR status={} {}", rec.status, rec.msg);
                }
            }
            Err(e) => {
                outcome.failed += 1;
                eprintln!("== {id_label} {id} ERROR {e}");
            }
        }
    }
    outcome.result = finish_scrape(outcome.ok_cnt, outcome.failed)?;
    Ok(outcome)
}

fn finalize_batch_done(done_path: &Path, stopped: bool, failed: usize) -> Result<std::result::Result<(), i32>> {
    if stopped {
        return Ok(Err(2));
    }
    if failed > 0 {
        log_line(&format!("INCOMPLETE fail={failed}; skip writing {}", done_path.display()));
        return Ok(Err(1));
    }
    fsutil::atomic_write(done_path, b"")?;
    Ok(Ok(()))
}

#[allow(clippy::too_many_arguments)]
fn record_batch_outcome(
    serial: &str,
    kind: &str,
    detail: &str,
    max_consecutive_fails: usize,
    stop: &AtomicBool,
    ok_cnt: &AtomicUsize,
    fail_cnt: &AtomicUsize,
    empty_cnt: &AtomicUsize,
    consec_fails: &AtomicUsize,
    prog_file: &Mutex<std::fs::File>,
    fail_file: &Mutex<std::fs::File>,
    d: usize,
    total: usize,
    t0: Instant,
) {
    match kind {
        "OK" => {
            ok_cnt.fetch_add(1, Ordering::Relaxed);
            consec_fails.store(0, Ordering::Relaxed);
        }
        "EMPTY" => {
            fail_cnt.fetch_add(1, Ordering::Relaxed);
            empty_cnt.fetch_add(1, Ordering::Relaxed);
            consec_fails.store(0, Ordering::Relaxed);
            if let Ok(mut f) = fail_file.lock() {
                let _ = writeln!(f, "{}", json!({"serial": serial, "kind": kind, "detail": detail}));
                let _ = f.flush();
            }
        }
        "NO_DCM_ID" => {
            fail_cnt.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut f) = fail_file.lock() {
                let _ = writeln!(f, "{}", json!({"serial": serial, "kind": kind, "detail": detail}));
                let _ = f.flush();
            }
        }
        _ => {
            fail_cnt.fetch_add(1, Ordering::Relaxed);
            let cf = consec_fails.fetch_add(1, Ordering::Relaxed) + 1;
            if let Ok(mut f) = fail_file.lock() {
                let _ = writeln!(f, "{}", json!({"serial": serial, "kind": kind, "detail": detail}));
                let _ = f.flush();
            }
            if max_consecutive_fails > 0 && cf >= max_consecutive_fails && !stop.swap(true, Ordering::Relaxed) {
                log_line(&format!("CIRCUIT BREAKER: consecutive_fails={cf}; stopping early"));
            }
        }
    }
    if let Ok(mut p) = prog_file.lock() {
        let _ = writeln!(p, "{}", json!({"serial": serial, "kind": kind}));
        if d % 100 == 0 {
            let _ = p.flush();
            let rate = d as f64 / t0.elapsed().as_secs_f64().max(1.0);
            log_line(&format!(
                "{d}/{total} ok={} fail={} ({rate:.2}/s)",
                ok_cnt.load(Ordering::Relaxed),
                fail_cnt.load(Ordering::Relaxed)
            ));
        }
    }
}

async fn run_prec_one_with_retry(
    client: &Client,
    cfg: &NtsEndpointConfig,
    serial: &str,
    evt: Option<&EvtInfo>,
    limiter: &RateLimiter,
    staging: &Path,
    stop: &AtomicBool,
) -> (String, String) {
    let mut last_kind = "EXC".to_string();
    let mut last_detail = String::new();
    let backoffs = [0u64, RETRY_BACKOFF_SECS[0], RETRY_BACKOFF_SECS[1]];
    for (attempt, &secs) in backoffs.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return ("SKIPPED".into(), "circuit_breaker".into());
        }
        if secs > 0 {
            tokio::time::sleep(Duration::from_secs(secs)).await;
        }
        if stop.load(Ordering::Relaxed) {
            return ("SKIPPED".into(), "circuit_breaker".into());
        }
        match scrape_prec_one(client, cfg, serial, evt, limiter).await {
            Err(e) => {
                last_kind = "EXC".into();
                last_detail = e.to_string().chars().take(200).collect();
                if attempt + 1 < backoffs.len() {
                    continue;
                }
                return (last_kind, last_detail);
            }
            Ok(rec) => match rec.status.as_str() {
                STATUS_OK => {
                    if rec.xml.is_empty() {
                        return ("EMPTY".into(), "missing xml".into());
                    }
                    let out_path = match staging_xml_path(staging, serial) {
                        Ok(p) => p,
                        Err(e) => return ("WRITE_ERR".into(), e.to_string()),
                    };
                    if let Err(e) = write_xml_atomic(&out_path, &rec.xml) {
                        return ("WRITE_ERR".into(), e.to_string().chars().take(200).collect());
                    }
                    return ("OK".into(), String::new());
                }
                STATUS_EMPTY => return ("EMPTY".into(), String::new()),
                STATUS_NO_DCM_ID => return ("NO_DCM_ID".into(), String::new()),
                other => {
                    last_kind = other.to_string();
                    last_detail = rec.msg.chars().take(200).collect();
                    if attempt + 1 < backoffs.len() {
                        continue;
                    }
                }
            },
        }
    }
    (last_kind, last_detail)
}

#[allow(clippy::too_many_arguments)]
async fn run_cgm_one_with_retry(
    client: &Client,
    cfg: &NtsEndpointConfig,
    serial: &str,
    dcm_id: &str,
    meta: &CgmMeta,
    limiter: &RateLimiter,
    staging: &Path,
    stop: &AtomicBool,
) -> (String, String) {
    let mut last_kind = "EXC".to_string();
    let mut last_detail = String::new();
    let backoffs = [0u64, RETRY_BACKOFF_SECS[0], RETRY_BACKOFF_SECS[1]];
    for (attempt, &secs) in backoffs.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return ("SKIPPED".into(), "circuit_breaker".into());
        }
        if secs > 0 {
            tokio::time::sleep(Duration::from_secs(secs)).await;
        }
        if stop.load(Ordering::Relaxed) {
            return ("SKIPPED".into(), "circuit_breaker".into());
        }
        match scrape_cgm_expc_one(client, cfg, serial, dcm_id, meta, limiter).await {
            Err(e) => {
                last_kind = "EXC".into();
                last_detail = e.to_string().chars().take(200).collect();
                if attempt + 1 < backoffs.len() {
                    continue;
                }
                return (last_kind, last_detail);
            }
            Ok(rec) => match rec.status.as_str() {
                STATUS_OK => {
                    if rec.xml.is_empty() {
                        return ("EMPTY".into(), "missing xml".into());
                    }
                    let out_path = match staging_xml_path(staging, serial) {
                        Ok(p) => p,
                        Err(e) => return ("WRITE_ERR".into(), e.to_string()),
                    };
                    if let Err(e) = write_xml_atomic(&out_path, &rec.xml) {
                        return ("WRITE_ERR".into(), e.to_string().chars().take(200).collect());
                    }
                    return ("OK".into(), String::new());
                }
                STATUS_EMPTY => return ("EMPTY".into(), String::new()),
                other => {
                    last_kind = other.to_string();
                    last_detail = rec.msg.chars().take(200).collect();
                    if attempt + 1 < backoffs.len() {
                        continue;
                    }
                }
            },
        }
    }
    (last_kind, last_detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_zero_or_huge_workers_and_non_finite_rps() {
        assert!(check_workers("--workers", 0).is_err());
        assert!(check_workers("--workers", MAX_WORKERS + 1).is_err());
        assert!(check_workers("--workers", 4).is_ok());
        assert!(check_rps("--rps", f64::NAN).is_err());
        assert!(check_rps("--rps", 0.0).is_err());
        assert!(check_rps("--rps", 3.0).is_ok());
    }

    #[test]
    fn non_ok_scrape_statuses_count_as_failures_and_exit_nonzero() {
        // 음성 대조(INV-10): Err 가 아닌 비-OK 상태만으로도 실패로 계수되고 exit != 0 이어야 한다.
        for status in [
            nts::STATUS_API_FAIL,
            STATUS_EMPTY,
            STATUS_NO_DCM_ID,
            nts::STATUS_IDENTITY_MISMATCH,
            "UNKNOWN",
        ] {
            let mut ok = 0usize;
            let mut failed = 0usize;
            assert!(
                !count_scrape_status(status, &mut ok, &mut failed),
                "{status} must not count as success"
            );
            assert_eq!((ok, failed), (0, 1), "{status}");
            assert_eq!(finish_scrape(ok, failed).unwrap(), Err(1), "{status}");
        }

        // 100% 실패 수집: ok=0 failed=N, 비정상 종료.
        let mut ok = 0usize;
        let mut failed = 0usize;
        for status in [nts::STATUS_API_FAIL, STATUS_EMPTY, STATUS_NO_DCM_ID] {
            count_scrape_status(status, &mut ok, &mut failed);
        }
        assert_eq!((ok, failed), (0, 3));
        assert_eq!(finish_scrape(ok, failed).unwrap(), Err(1));

        // 혼합: OK 1건 + 실패 3건 => ok=1 failed=3, 비정상 종료.
        let mut ok = 0usize;
        let mut failed = 0usize;
        for status in [STATUS_OK, nts::STATUS_API_FAIL, STATUS_EMPTY, STATUS_NO_DCM_ID] {
            count_scrape_status(status, &mut ok, &mut failed);
        }
        assert_eq!((ok, failed), (1, 3));
        assert_eq!(finish_scrape(ok, failed).unwrap(), Err(1));
    }

    #[test]
    fn ok_scrape_statuses_count_as_success_and_exit_zero() {
        // 양성 대조(INV-10): OK 만 있으면 모두 성공으로 계수되고 exit 0.
        let mut ok = 0usize;
        let mut failed = 0usize;
        for _ in 0..3 {
            assert!(count_scrape_status(STATUS_OK, &mut ok, &mut failed));
        }
        assert_eq!((ok, failed), (3, 0));
        assert_eq!(finish_scrape(ok, failed).unwrap(), Ok(()));
    }

    fn fake_view(status: &str) -> ScrapeRecordView {
        ScrapeRecordView {
            status: status.to_string(),
            msg: "fake".to_string(),
            summary: "content 0".to_string(),
            title: "fake title".to_string(),
        }
    }

    #[tokio::test]
    async fn scrape_loop_wiring_counts_non_ok_records_as_failures() {
        // 음성 대조(INV-10, 배선 가드): 헬퍼가 아니라 두 서브커맨드가 위임하는 루프 자체를
        // 거친다. 루프가 상태를 보지 않고 무조건 성공으로 세면(원래 #14 버그) 여기서 깨진다.
        for id_label in ["serial", "dcm_id"] {
            for status in [
                nts::STATUS_API_FAIL,
                STATUS_EMPTY,
                STATUS_NO_DCM_ID,
                nts::STATUS_IDENTITY_MISMATCH,
                "UNKNOWN",
            ] {
                let outcome = run_scrape_loop(id_label, vec!["1".to_string()], |_id| async move {
                    Ok(fake_view(status))
                })
                .await
                .unwrap();
                assert_eq!(
                    (outcome.ok_cnt, outcome.failed),
                    (0, 1),
                    "{id_label} {status}"
                );
                assert_eq!(outcome.result, Err(1), "{id_label} {status}");
            }
        }

        // 혼합 + fetch Err: OK 1건만 성공, 비-OK 와 Err 는 모두 실패로 계수되고 비정상 종료.
        let outcome = run_scrape_loop(
            "serial",
            vec!["ok".to_string(), "bad".to_string(), "err".to_string()],
            |id| async move {
                match id.as_str() {
                    "ok" => Ok(fake_view(STATUS_OK)),
                    "bad" => Ok(fake_view(nts::STATUS_API_FAIL)),
                    _ => Err(anyhow!("fake network error")),
                }
            },
        )
        .await
        .unwrap();
        assert_eq!((outcome.ok_cnt, outcome.failed), (1, 2));
        assert_eq!(outcome.result, Err(1));
    }

    #[tokio::test]
    async fn scrape_loop_wiring_counts_ok_records_as_success() {
        // 양성 대조(INV-10): 루프를 거친 전건 OK 는 모두 성공으로 계수되고 정상 종료한다.
        for id_label in ["serial", "dcm_id"] {
            let outcome = run_scrape_loop(
                id_label,
                vec!["1".to_string(), "2".to_string(), "3".to_string()],
                |_id| async move { Ok(fake_view(STATUS_OK)) },
            )
            .await
            .unwrap();
            assert_eq!((outcome.ok_cnt, outcome.failed), (3, 0), "{id_label}");
            assert_eq!(outcome.result, Ok(()), "{id_label}");
        }
    }

    #[test]
    fn finalize_batch_done_blocks_on_failures_or_stop() {
        let dir = std::env::temp_dir().join(format!("klaw_nts_done_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let done = dir.join("nts_batch.DONE");

        let _ = fs::remove_file(&done);
        assert_eq!(finalize_batch_done(&done, true, 0).unwrap(), Err(2));
        assert!(!done.exists());

        assert_eq!(finalize_batch_done(&done, false, 3).unwrap(), Err(1));
        assert!(!done.exists());

        assert_eq!(finalize_batch_done(&done, false, 0).unwrap(), Ok(()));
        assert!(done.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn join_batch_handles_counts_panics_as_failures() {
        let fail_cnt = AtomicUsize::new(0);
        let handles = vec![
            tokio::spawn(async {}),
            tokio::spawn(async {
                panic!("boom in batch task");
            }),
        ];
        join_batch_handles(handles, &fail_cnt).await;
        assert_eq!(fail_cnt.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn validate_nts_endpoint_url_enforces_https_or_loopback_without_query_or_userinfo() {
        // 양성 대조(INV-10): 기본 https 와 루프백 http(IPv4·IPv6·localhost)는 통과한다.
        for ok_url in [
            nts::DEFAULT_ACTION_URL,
            nts::DEFAULT_LAW_PREC_URL,
            "http://127.0.0.1:18080/action.do",
            "http://[::1]:18080/precInfoP.do",
            "http://localhost:18080/action.do",
        ] {
            assert_eq!(
                validate_nts_endpoint_url("--nts-action-url", ok_url).unwrap(),
                ok_url
            );
        }

        // 음성 대조(INV-10): 외부 평문 http·localhost 접두/접미 사칭·쿼리·조각·
        // 사용자명/비밀번호 단독 userinfo·기타 스킴은 모두 거부하며,
        // 파싱 실패 오류 메시지에 원문 비밀번호가 평문으로 노출되지 않아야 한다.
        for bad_url in [
            "http://example.test/action.do",
            "http://localhost.evil.test/action.do",
            "http://evil-localhost/action.do",
            "http://127.0.0.1.evil.test/action.do",
            "https://taxlaw.nts.go.kr/action.do?x=1",
            "https://taxlaw.nts.go.kr/action.do?",
            "https://taxlaw.nts.go.kr/action.do#frag",
            "https://user:secret_pw@taxlaw.nts.go.kr/action.do",
            "https://user@taxlaw.nts.go.kr/action.do",
            "https://:only_pass_token@taxlaw.nts.go.kr/action.do",
            "ftp://taxlaw.nts.go.kr/action.do",
            "not a url",
            "",
        ] {
            let err = validate_nts_endpoint_url("--nts-action-url", bad_url)
                .expect_err(&format!("{bad_url} must be rejected"))
                .to_string();
            assert!(!err.contains("secret_pw"), "err leaked secret_pw: {err}");
            assert!(
                !err.contains("only_pass_token"),
                "err leaked only_pass_token: {err}"
            );
        }

        // 파싱 실패 경로(잘못된 포트 + userinfo 동반)에서도 원문 자격 증명이 오류 문자열에 남지 않는다.
        for malformed_with_secret in [
            "https://user:leak_canary_alpha@host:99999/action.do",
            "https://:leak_canary_beta@host:99999/action.do",
            "http://admin:leak_canary_gamma@[::1:bad/action.do",
        ] {
            let err = validate_nts_endpoint_url("--nts-action-url", malformed_with_secret)
                .expect_err("malformed URL must fail")
                .to_string();
            for canary in [
                "leak_canary_alpha",
                "leak_canary_beta",
                "leak_canary_gamma",
                "admin:",
                "user:",
            ] {
                assert!(
                    !err.contains(canary),
                    "parse failure error leaked '{canary}': {err}"
                );
            }
        }
    }
}
