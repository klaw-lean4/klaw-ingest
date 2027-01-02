use crate::nts::{
    extract_dcm_id, make_nts_client, scrape_cgm_expc_one, scrape_prec_one, CgmMeta, EvtInfo,
    NtsEndpointConfig, RETRY_BACKOFF_SECS, STATUS_EMPTY, STATUS_NO_DCM_ID, STATUS_OK,
};
use crate::fsutil::{atomic_write, body_file_name, hardlink_or_copy, safe_body_path};
use crate::rate::RateLimiter;
use crate::targets::{KeyField, NtsMode, TargetMode, TargetSpec};
use crate::xml_util::{
    body_has_date_tag, is_safe_serial, parse_list_page_checked, redact_list_xml_bytes, redact_oc,
    repair_bai_pvcs_body, validate_body_xml, validate_body_xml_with_date_policy, validate_xml,
    CatalogItem, XmlVerdict,
};
use anyhow::{anyhow, Context, Result};
use chrono::Local;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;
use url::Url;

const DISPLAY: usize = 100;
const MAX_RETRIES: usize = 6;
const MAX_BACKOFF_SECS: f64 = 30.0;
/// 목록 페이지 상한 (#910). klaw-kb 목록 수집기와 같은 10,000장(항목 1,000,000건)이다.
const MAX_LIST_PAGES: usize = 10_000;

#[derive(Debug, Clone)]
pub struct FetchConfig {
    pub oc: String,
    pub base_url: String,
    pub snapshot: PathBuf,
    pub reuse_from: Option<PathBuf>,
    pub rps: f64,
    pub workers: usize,
    pub limit: usize,
    pub list_only_override: bool,
    pub include_nts: bool,
    pub nts_rps: f64,
    pub nts_workers: usize,
    pub nts_max_consecutive_fails: usize,
    pub nts_limit: usize,
    pub nts_staging: Option<PathBuf>,
    pub nts_endpoints: NtsEndpointConfig,
}

#[derive(Debug, Serialize)]
struct ManifestRecord<'a> {
    serial: &'a str,
    law_id: &'a str,
    name: &'a str,
    kind: &'a str,
    eff: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: &'a Option<String>,
    bytes: u64,
    sha256: String,
}

#[derive(Debug, Serialize)]
struct UnavailRecord {
    serial: String,
    name: String,
    reason: String,
    /// 결정적 상류 결함 분류 범주 (#119). 명시적 unavailable(상류 응답의 "없습니다" 등)은
    /// 빈 값이라 직렬화하지 않는다(구 기록 호환).
    #[serde(skip_serializing_if = "String::is_empty", default)]
    category: String,
    /// 실패 당시 시행일. 시행일이 바뀌면 다시 시도한다 (#767).
    #[serde(skip_serializing_if = "String::is_empty")]
    eff: String,
    /// `law` 또는 `nts`. 라우팅이 바뀌면 다시 시도한다 (#767).
    route: &'static str,
}

#[derive(Debug, Serialize, Deserialize)]
struct FailRecord {
    serial: String,
    name: String,
    error: String,
}

pub struct StatusStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl StatusStore {
    pub fn new(snapshot: &Path) -> Self {
        Self {
            path: snapshot.join("status.json"),
            lock: Mutex::new(()),
        }
    }

    /// 다른 타깃의 기록을 지우지 않는다. `status.json` 이 손상됐거나 객체가 아니면 쓰지 않고 오류를 낸다 (#767).
    /// 읽기·고치기·쓰기를 파일 잠금으로 직렬화해 다른 프로세스의 기록도 덮어쓰지 않는다 (#911).
    pub async fn update(&self, target: &str, mut info: serde_json::Value) -> Result<()> {
        let _g = self.lock.lock().await;
        let lock_path = self
            .path
            .parent()
            .map(|p| p.join(".status.lock"))
            .unwrap_or_else(|| std::path::PathBuf::from(".status.lock"));
        let _flock = crate::fsutil::lock_exclusive_file_async(lock_path).await?;
        let mut root: serde_json::Map<String, serde_json::Value> = match std::fs::read(&self.path) {
            Ok(raw) => match serde_json::from_slice::<serde_json::Value>(&raw) {
                Ok(serde_json::Value::Object(m)) => m,
                Ok(_) => {
                    return Err(anyhow!(
                        "status file {} is not a JSON object; refusing to overwrite other targets' records",
                        self.path.display()
                    ))
                }
                Err(e) => {
                    return Err(anyhow!(
                        "status file {} is corrupt ({e}); refusing to overwrite other targets' records",
                        self.path.display()
                    ))
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::Map::new(),
            Err(e) => {
                return Err(anyhow!(
                    "read status file {}: {e}",
                    self.path.display()
                ))
            }
        };
        if let Some(obj) = info.as_object_mut() {
            obj.insert(
                "updated_at".to_string(),
                serde_json::Value::String(Local::now().format("%Y-%m-%d %H:%M:%S").to_string()),
            );
        }
        root.insert(target.to_string(), info);
        let data = serde_json::to_vec_pretty(&root)
            .with_context(|| format!("serialize status {}", self.path.display()))?;
        atomic_write(&self.path, &data)
    }
}


fn is_valid_cached_file(path: &Path) -> bool {
    std::fs::metadata(path).map(|m| m.len() >= 40).unwrap_or(false)
}

fn is_valid_cached_xml(path: &Path) -> bool {
    if !is_valid_cached_file(path) {
        return false;
    }
    match std::fs::read(path) {
        Ok(data) => matches!(validate_xml(&data), XmlVerdict::Valid),
        Err(_) => false,
    }
}

/// `run_target` 종료 오류 분류. `main` 이 이미 기록된 `incomplete`/`interrupted` 상태를
/// `phase: "error"` 로 덮어쓰거나 순수 SIGINT 중단을 종료 코드 1 로 바꾸지 않게 한다 (#767).
#[derive(Debug)]
pub struct TargetRunError {
    pub message: String,
    pub pure_interrupt: bool,
    pub status_recorded: bool,
}

impl std::fmt::Display for TargetRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for TargetRunError {}

/// 이번 실행에서 목록 수집을 완료한 `list/` 디렉터리 집합. 리눅스 coarse mtime 지연이나
/// 하드링크 mtime 보존 때문에 같은 실행의 목록을 놓치지 않도록 프로세스 안에서 직접 추적한다 (#767).
static COMPLETED_LIST_DIRS: OnceLock<std::sync::Mutex<HashSet<PathBuf>>> = OnceLock::new();

fn completed_list_dirs() -> &'static std::sync::Mutex<HashSet<PathBuf>> {
    COMPLETED_LIST_DIRS.get_or_init(|| std::sync::Mutex::new(HashSet::new()))
}

/// 새 실행이 시작될 때 이번 실행의 완료 목록 집합을 초기화한다 (#767).
pub fn mark_run_started() {
    if let Ok(mut set) = completed_list_dirs().lock() {
        set.clear();
    }
}

fn mark_list_completed_this_run(list_dir: &Path) {
    if let Ok(mut set) = completed_list_dirs().lock() {
        set.insert(list_dir.to_path_buf());
    }
}

fn completed_list_this_run(list_dir: &Path) -> bool {
    completed_list_dirs()
        .lock()
        .map(|set| set.contains(list_dir))
        .unwrap_or(false)
}

/// JSONL 을 줄 단위로 읽는다. 잘못된 UTF-8 줄이나 읽지 못한 줄에서 뒤를 조용히 버리지 않고 오류를 낸다 (#767).
fn read_jsonl(path: &Path) -> Result<Vec<String>> {
    let raw = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let mut out = Vec::new();
    for (idx, line) in raw.split(|b| *b == b'\n').enumerate() {
        let line = std::str::from_utf8(line).map_err(|e| {
            anyhow!(
                "{} line {} is not valid UTF-8: {e}",
                path.display(),
                idx + 1
            )
        })?;
        out.push(line.to_string());
    }
    Ok(out)
}

fn unavail_key(serial: &str, eff: &str, route: &str) -> String {
    format!("{serial}\u{1f}{eff}\u{1f}{route}")
}

const ROUTE_LAW: &str = "law";
const ROUTE_NTS: &str = "nts";

/// `unavailable.jsonl` 한 줄의 내용. 구 기록에는 `category` 가 없을 수 있다 (#119).
#[derive(Debug, Clone, PartialEq, Eq)]
struct UnavailEntry {
    serial: String,
    eff: String,
    route: String,
    reason: String,
    category: String,
}

/// 기록의 범주: `category` 필드가 있으면 그것, 없으면(구 기록) `reason` 의
/// `[범주]` 접두사를 쓰고, 그것도 없으면 `explicit_unavailable` 로 본다 (#119).
fn unavailable_category(category_field: Option<&str>, reason: &str) -> String {
    if let Some(c) = category_field.map(str::trim).filter(|c| !c.is_empty()) {
        return c.to_string();
    }
    if let Some(rest) = reason.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let tag = rest[..end].trim();
            if !tag.is_empty() {
                // 구 기록의 [unavailable_drift] 태그는 serial_drift 범주와 같다.
                return if tag == "unavailable_drift" {
                    "serial_drift".to_string()
                } else {
                    tag.to_string()
                };
            }
        }
    }
    "explicit_unavailable".to_string()
}

fn parse_unavailable_entries(path: &Path) -> Result<Vec<UnavailEntry>> {
    let mut out = Vec::new();
    if !path.exists() {
        return Ok(out);
    }
    let lines = read_jsonl(path)?;
    for (idx, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line).with_context(|| {
            format!("{} line {} is not JSON", path.display(), idx + 1)
        })?;
        let Some(serial) = v.get("serial").and_then(|x| x.as_str()) else {
            return Err(anyhow!(
                "{} line {} has no serial",
                path.display(),
                idx + 1
            ));
        };
        let reason = v.get("reason").and_then(|x| x.as_str()).unwrap_or("");
        // 예전 기록에는 eff/route 가 없다. eff 가 없는 기록은 어느 시행일과도 맞추고(구 스냅샷 호환),
        // route 가 없으면 법령 API 경로에서 실패한 것으로 본다.
        let eff = v.get("eff").and_then(|x| x.as_str()).unwrap_or("*");
        let route = v.get("route").and_then(|x| x.as_str()).unwrap_or(ROUTE_LAW);
        let category = unavailable_category(v.get("category").and_then(|x| x.as_str()), reason);
        out.push(UnavailEntry {
            serial: serial.to_string(),
            eff: eff.to_string(),
            route: route.to_string(),
            reason: reason.to_string(),
            category,
        });
    }
    Ok(out)
}

fn load_unavailable(path: &Path) -> Result<HashMap<String, UnavailEntry>> {
    let mut out = HashMap::new();
    for e in parse_unavailable_entries(path)? {
        let key = unavail_key(&e.serial, &e.eff, &e.route);
        out.insert(key, e);
    }
    Ok(out)
}

fn unavailable_hit(
    set: &HashMap<String, UnavailEntry>,
    serial: &str,
    eff: &str,
    route: &str,
) -> bool {
    set.contains_key(&unavail_key(serial, eff, route))
        || set.contains_key(&unavail_key(serial, "*", route))
}

/// 최종 status 의 `unavailable_items` — `unavailable.jsonl` 의 전건을 serial 순으로
/// 결정적이게 돌려준다 (#119).
fn load_unavailable_status_items(path: &Path) -> Result<Vec<serde_json::Value>> {
    let mut entries = parse_unavailable_entries(path)?;
    entries.sort_by(|a, b| {
        a.serial
            .cmp(&b.serial)
            .then_with(|| a.eff.cmp(&b.eff))
            .then_with(|| a.route.cmp(&b.route))
    });
    Ok(entries
        .into_iter()
        .map(|e| {
            serde_json::json!({
                "serial": e.serial,
                "category": e.category,
                "reason": e.reason,
            })
        })
        .collect())
}

/// 같은 스냅샷 `out_dir/failed.jsonl` 과 `reuse_from/<target>/failed.jsonl` 에서
/// `serial -> 과거 오류 목록` 을 읽는다 (#119). 깨진 JSONL 이면 오류로 멈춘다(fail-closed).
///
/// 이전 스냅샷에서 이미 결정적 unavailable 로 승격돼 `failed.jsonl` 이 지워진
/// 항목은 `reuse_from/<target>/unavailable.jsonl` 의 사유에 남은 원 오류를
/// 반복 증거로 되살린다. 그러지 않으면 새 스냅샷마다 분류까지 두 번의 실행이
/// 필요한 진동이 생긴다. 원 오류 범주가 기록 범주와 맞을 때만 되살린다.
fn load_prior_failures(
    out_dir: &Path,
    prev_target_dir: Option<&Path>,
) -> Result<HashMap<String, Vec<String>>> {
    let mut paths = vec![out_dir.join("failed.jsonl")];
    if let Some(d) = prev_target_dir {
        paths.push(d.join("failed.jsonl"));
    }
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for path in paths {
        if !path.exists() {
            continue;
        }
        let lines = read_jsonl(&path)?;
        for (idx, line) in lines.iter().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let v: serde_json::Value = serde_json::from_str(line).with_context(|| {
                format!("{} line {} is not a failed record", path.display(), idx + 1)
            })?;
            let Some(serial) = v.get("serial").and_then(|x| x.as_str()) else {
                return Err(anyhow!(
                    "{} line {} has no serial",
                    path.display(),
                    idx + 1
                ));
            };
            let error = v.get("error").and_then(|x| x.as_str()).unwrap_or("");
            map.entry(serial.to_string())
                .or_default()
                .push(error.to_string());
        }
    }
    if let Some(d) = prev_target_dir {
        for entry in parse_unavailable_entries(&d.join("unavailable.jsonl"))? {
            let Some(original) = [
                "deterministic upstream failure repeated from prior run: ",
                "confirmed by in-run refetch: ",
                "repeated from prior run: ",
            ]
            .iter()
            .find_map(|marker| entry.reason.split_once(marker).map(|(_, rest)| rest))
            else {
                continue;
            };
            if failure_category(original) == Some(entry.category.as_str()) {
                map.entry(entry.serial).or_default().push(original.to_string());
            }
        }
    }
    Ok(map)
}

fn has_valid_http_host(url: &str) -> bool {
    let Some(after_scheme) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = match after_scheme.find(['/', '?', '#']) {
        Some(idx) => &after_scheme[..idx],
        None => after_scheme,
    };
    let host_port = match authority.rsplit_once('@') {
        Some((userinfo, hp)) => {
            if userinfo.is_empty() {
                return false;
            }
            hp
        }
        None => authority,
    };
    if let Some(rest_v6) = host_port.strip_prefix('[') {
        let Some((v6_host, tail)) = rest_v6.split_once(']') else {
            return false;
        };
        if v6_host.is_empty() {
            return false;
        }
        match tail.strip_prefix(':') {
            Some(port) => !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()),
            None => tail.is_empty(),
        }
    } else {
        match host_port.split_once(':') {
            Some((host, port)) => {
                !host.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
            }
            None => !host_port.is_empty(),
        }
    }
}

/// C0 ASCII 공백 바이트(`0x09..=0x0D`: `\t`, `\n`, `\x0B` VT, `\x0C` FF, `\r`)와
/// `' '`(`0x20`) 6종을 판정한다 (#138).
/// WHATWG `u8::is_ascii_whitespace` / `str::trim_ascii` 는 `0x0B`(VT)를 제외하므로,
/// 재시도 래퍼 경계(`url` 공백 차단 및 공백 전용 `detail` 언랩 차단)에서 일관되게 사용한다.
#[inline]
const fn is_ascii_c0_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t'..=b'\r')
}

/// 재시도 래퍼(`failed after N attempts for <url>: <last_err>`)에서 마지막 시도의
/// 오류 문구만 떼어낸다. 이 코드가 생성한 래퍼가 아니면 원문 그대로 돌려준다 (#122, #138).
fn last_attempt_error(error: &str) -> &str {
    let mut cur = error;
    while let Some(rest) = cur.strip_prefix("failed after ") {
        let Some((attempts, after_attempts)) = rest.split_once(" attempts for ") else {
            break;
        };
        if attempts.is_empty()
            || !attempts.bytes().all(|b| b.is_ascii_digit())
            || attempts.bytes().all(|b| b == b'0')
        {
            break;
        }
        let Some((url, detail)) = after_attempts.split_once(": ") else {
            break;
        };
        if !has_valid_http_host(url)
            || url.bytes().any(is_ascii_c0_whitespace)
            || detail.bytes().all(is_ascii_c0_whitespace)
        {
            break;
        }
        cur = detail;
    }
    cur
}

/// 실패 오류 문구에서 `body serial mismatch ... got '<숫자>'` 의 본문 serial 을 뽑는다.
/// 이 코드가 생성한 문구의 접두사(`body serial mismatch on <`)로 시작할 때만 읽고,
/// `got` 값이 0 이거나 숫자가 아니면 드리프트가 아니므로 `None` (#119, #122).
fn serial_drift_got(error: &str) -> Option<&str> {
    let after = error.strip_prefix("body serial mismatch on <")?;
    let (_, after) = after.split_once(">: expected '")?;
    let (_, got) = after.split_once(", got '")?;
    let got = got.strip_suffix('\'')?;
    if !got.is_empty() && got.bytes().all(|b| b.is_ascii_digit()) && got != "0" {
        Some(got)
    } else {
        None
    }
}

/// 결정적 상류 결함의 실패 범주 (#119, #122).
///
/// 상류 ApiError 메시지 본문에는 임의 텍스트가 들어올 수 있으므로 `contains` 로 훑지
/// 않고, 이 코드가 생성한 문구·접두사에만 맞춘다(#122). `failed after N attempts for
/// <url>: ...` 래퍼는 벗겨 마지막 시도 오류에서 판정한다.
///
/// - `http_500`, `http_404`: `HTTP 500 [reason]`·`HTTP 404 [reason]`
/// - `html`: `received HTML instead of API XML`·`received <html> root instead of API XML`
/// - `ill_formed_xml`: `XML parse error: ...`·`unclosed XML tag`·`unexpected closing tag`
/// - `serial_drift`: lsStmd 본문 serial 불일치 생성 문구, got 이 0 아닌 숫자
/// - `prec_kind_mismatch`: prec 사건번호 동등성을 확정할 수 없는 불일치 생성 문구
/// - `nts_identity_mismatch`: NTS 응답 신원 불일치 생성 문구
/// - HTTP 429/502/503/504·네트워크 오류·인증·날짜/종류 불일치는 범주가 없어( `None` )
///   기존 failed 로 남는다.
fn failure_category(error: &str) -> Option<&'static str> {
    let detail = last_attempt_error(error);
    if detail == "HTTP 500" || detail.starts_with("HTTP 500 ") {
        Some("http_500")
    } else if detail == "HTTP 404" || detail.starts_with("HTTP 404 ") {
        Some("http_404")
    } else if detail == "received HTML instead of API XML"
        || detail == "received <html> root instead of API XML"
    {
        Some("html")
    } else if detail.starts_with("XML parse error: ")
        || detail == "unclosed XML tag"
        || detail == "unexpected closing tag"
    {
        Some("ill_formed_xml")
    } else if serial_drift_got(detail).is_some() {
        Some("serial_drift")
    } else if detail.starts_with("body kind mismatch on <사건번호>: expected '")
        && detail.contains("', got '")
        && detail.ends_with('\'')
    {
        Some("prec_kind_mismatch")
    } else if detail.starts_with("IDENTITY_MISMATCH: nts identity mismatch: expected ntstDcmId ")
        || detail.starts_with("nts identity mismatch: expected ntstDcmId ")
    {
        Some("nts_identity_mismatch")
    } else {
        None
    }
}

/// 반복 증거로 unavailable 분류가 허용되는 (타깃, 범주) 행렬 (#119).
/// 행렬 밖 조합은 과거 기록이 있어도 failed 로 남는다.
const DETERMINISTIC_UNAVAILABLE_MATRIX: &[(&str, &str)] = &[
    ("lsDelegated", "http_500"),
    ("lsDelegated", "html"),
    ("thdCmp_deleg", "ill_formed_xml"),
    ("thdCmp_deleg", "http_500"),
    ("thdCmp_cite", "html"),
    ("eflaw_history", "ill_formed_xml"),
    ("eflaw_history", "http_500"),
    ("ordin", "http_404"),
    ("lsStmd", "serial_drift"),
    ("prec", "prec_kind_mismatch"),
    ("prec", "nts_identity_mismatch"),
];

/// NTS 신원 불일치 오류에서 기대/실제 `ntstDcmId` 를 뽑는다 (#14).
/// 구 기록은 `got` 이 없을 수 있어 그 경우 `None` 이다.
fn nts_identity_id<'a>(error: &'a str, marker: &str) -> Option<&'a str> {
    let after = error.split(marker).nth(1)?;
    let token = after
        .split(|c: char| c == ',' || c.is_whitespace())
        .next()?;
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

/// 이번 실행의 실패가 "같은 serial 이 과거에도 같은 범주로 실패"한 결정적 상류 결함이면
/// (범주, unavailable 사유)를 돌려준다 (#119).
///
/// - 행렬(타깃×범주)에 있는 조합만 분류한다.
/// - 과거 기록에 같은 serial·같은 범주가 있어야 한다(serial_drift 는 got serial 까지 같아야 함).
/// - 신선한 실패가 있을 때만 분류하므로 상류가 고치면 본문을 받아 복구된다.
fn deterministic_unavailable_reason(
    spec: &TargetSpec,
    serial: &str,
    error: &str,
    prior_failures: &HashMap<String, Vec<String>>,
) -> Option<(&'static str, String)> {
    let category = failure_category(error)?;
    if !DETERMINISTIC_UNAVAILABLE_MATRIX
        .iter()
        .any(|(target, cat)| *target == spec.dir_name && *cat == category)
    {
        return None;
    }
    let prior = prior_failures.get(serial)?;
    let detail = last_attempt_error(error);
    let repeated = if category == "serial_drift" {
        let got = serial_drift_got(detail)?;
        prior.iter().any(|pe| {
            failure_category(pe) == Some("serial_drift")
                && serial_drift_got(last_attempt_error(pe)) == Some(got)
        })
    } else if category == "prec_kind_mismatch" {
        // 사건번호 불일치는 기대/실제 쌍이 완전히 같은 기록만 반복 증거다.
        // 다른 불일치가 새로 생긴 경우를 과거 기록으로 굳히지 않는다.
        prior.iter().any(|pe| pe == error)
    } else if category == "nts_identity_mismatch" {
        // 기대 신원이 같고, 실제 신원이 양쪽에 기록돼 있으면 그것도 같아야 한다.
        // 구 기록(`got` 없음)은 기대 신원 일치만으로 반복 증거로 본다.
        let expected = nts_identity_id(error, "expected ntstDcmId ");
        let got = nts_identity_id(error, ", got ");
        expected.is_some()
            && prior.iter().any(|pe| {
                failure_category(pe) == Some("nts_identity_mismatch")
                    && nts_identity_id(pe, "expected ntstDcmId ") == expected
                    && nts_identity_id(pe, ", got ").is_none_or(|pg| Some(pg) == got)
            })
    } else {
        prior
            .iter()
            .any(|pe| failure_category(pe) == Some(category))
    };
    if !repeated {
        return None;
    }
    let reason = if category == "serial_drift" {
        let got = serial_drift_got(detail).unwrap_or("");
        format!(
            "[unavailable_drift] catalog serial {serial} but body serial {got} repeated from prior run: {error}"
        )
    } else {
        format!("[{category}] deterministic upstream failure repeated from prior run: {error}")
    };
    Some((category, reason))
}

/// 같은 실행 안에서 본문을 한 번 더 받아 같은 serial 드리프트가 재현되면
/// unavailable 사유를 돌려준다 (#14).
///
/// 2026-12-31 스냅샷 lsStmd 290519 는 과거 실행에서 네트워크 오류로만
/// 실패해 같은 범주의 반복 증거가 없었고, 드리프트(본문 serial 293987)를
/// 처음 본 실행에서는 failed 로 남았다. 드리프트는 본문 신원이 카탈로그와
/// 다른 결정적 응답이라, 같은 실행의 재요청에서 같은 got serial 이 다시
/// 나오면 두 번의 신선한 관측으로 반복 증거를 대신할 수 있다. 재요청이
/// 정상 본문을 주면 호출자가 그 본문을 쓰고, 다른 got·다른 오류면
/// 종전대로 failed 로 남긴다(fail-closed). 행렬 밖 타깃은 분류하지 않는다.
fn in_run_serial_drift_reason(
    spec: &TargetSpec,
    serial: &str,
    first_error: &str,
    second_error: &str,
) -> Option<String> {
    if !DETERMINISTIC_UNAVAILABLE_MATRIX
        .iter()
        .any(|(target, cat)| *target == spec.dir_name && *cat == "serial_drift")
    {
        return None;
    }
    let got = serial_drift_got(first_error)?;
    if serial_drift_got(second_error) != Some(got) {
        return None;
    }
    Some(format!(
        "[unavailable_drift] catalog serial {serial} but body serial {got} confirmed by in-run refetch: {second_error}"
    ))
}

/// unavailable 기록을 파일에 쓰고 flush·fsync 까지 마쳐야 성공으로 본다 (#911).
/// 쓰기 오류를 버리고 카운터만 올리면 phase 가 done 이 되고 기록만 조용히 사라진다.
fn write_unavail_record(uf: &mut std::fs::File, rec: &UnavailRecord) -> Result<(), String> {
    use std::io::Write;
    let line = serde_json::to_string(rec).map_err(|e| e.to_string())?;
    writeln!(uf, "{line}").map_err(|e| e.to_string())?;
    uf.flush().map_err(|e| e.to_string())?;
    uf.sync_data().map_err(|e| e.to_string())?;
    Ok(())
}

/// unavailable 기록을 쓰고 카운터를 올린다. 쓰기 실패는 failed 로 남긴다 (#119).
async fn record_unavailable(
    unavail_file: &Arc<Mutex<std::fs::File>>,
    unavail_now: &Arc<AtomicUsize>,
    failed_vec: &Arc<Mutex<Vec<FailRecord>>>,
    rec: UnavailRecord,
) {
    let mut uf = unavail_file.lock().await;
    match write_unavail_record(&mut uf, &rec) {
        Ok(()) => {
            drop(uf);
            unavail_now.fetch_add(1, Ordering::Relaxed);
        }
        Err(e) => {
            drop(uf);
            failed_vec.lock().await.push(FailRecord {
                serial: rec.serial,
                name: rec.name,
                error: format!("unavailable 기록 실패: {e}"),
            });
        }
    }
}

fn load_prev_eff_map(reuse_dir: &Path) -> Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    let cat_path = reuse_dir.join("catalog.jsonl");
    for (idx, line) in read_jsonl(&cat_path)?.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let item: CatalogItem = serde_json::from_str(line).with_context(|| {
            format!("{} line {} is not a catalog item", cat_path.display(), idx + 1)
        })?;
        if item.serial.is_empty() {
            return Err(anyhow!(
                "{} line {} has an empty serial",
                cat_path.display(),
                idx + 1
            ));
        }
        if let Some(prev) = map.insert(item.serial.clone(), item.eff.clone()) {
            if prev != item.eff {
                return Err(anyhow!(
                    "{} has duplicate serial '{}' with different eff ('{}' vs '{}')",
                    cat_path.display(),
                    item.serial,
                    prev,
                    item.eff
                ));
            }
        }
    }
    Ok(map)
}

/// 이전 실행이 남긴 `manifest.jsonl` 의 `serial -> (eff, sha256)`. 파일이 없으면 `None`
/// (대조할 기록이 없음), 있는데 깨졌으면 오류로 멈춘다 (#814).
fn load_manifest_sha_map(dir: &Path) -> Result<Option<HashMap<String, (String, String)>>> {
    let path = dir.join("manifest.jsonl");
    if !path.exists() {
        return Ok(None);
    }
    let mut map: HashMap<String, (String, String)> = HashMap::new();
    for (idx, line) in read_jsonl(&path)?.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let rec: serde_json::Value = serde_json::from_str(line).with_context(|| {
            format!(
                "{} line {} is not a manifest record",
                path.display(),
                idx + 1
            )
        })?;
        let serial = rec.get("serial").and_then(|v| v.as_str()).unwrap_or("");
        let eff = rec.get("eff").and_then(|v| v.as_str()).unwrap_or("");
        let sha = rec.get("sha256").and_then(|v| v.as_str()).unwrap_or("");
        if serial.is_empty() || sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(anyhow!(
                "{} line {} has an empty serial or malformed sha256",
                path.display(),
                idx + 1
            ));
        }
        let entry = (eff.to_string(), sha.to_ascii_lowercase());
        if let Some(prev) = map.insert(serial.to_string(), entry.clone()) {
            if prev != entry {
                return Err(anyhow!(
                    "{} has duplicate serial '{}' with different eff/sha256",
                    path.display(),
                    serial
                ));
            }
        }
    }
    Ok(Some(map))
}

/// 본문 날짜 태그가 없는 타깃은 `eff` 가 같아도 본문 파일만 다른 판본으로 바뀌면
/// 카탈로그 대조만으로는 알 수 없다. 이전 manifest 기록이 있으면 해시까지 대조하고,
/// 기록에 없는 serial·해시 불일치는 캐시를 믿지 않는다(다시 받는다) (#814).
/// 날짜 태그가 있는 타깃과 manifest 가 없는 옛 스냅샷은 기존 판정을 유지한다.
fn manifest_body_ok(
    manifest: &Option<HashMap<String, (String, String)>>,
    spec: &TargetSpec,
    item: &CatalogItem,
    alt_serial: &str,
    path: &Path,
) -> bool {
    if body_has_date_tag(spec) {
        return true;
    }
    let Some(map) = manifest else {
        return true;
    };
    // 레거시 id 로 기록된 manifest 도 같은 항목으로 본다(eff 맵의 레거시 대조와 동일).
    let Some((eff, sha)) = map.get(&item.serial).or_else(|| map.get(alt_serial)) else {
        return false;
    };
    if eff != &item.eff {
        return false;
    }
    match std::fs::read(path) {
        Ok(raw) => {
            let mut hasher = Sha256::new();
            hasher.update(&raw);
            hex::encode(hasher.finalize()) == *sha
        }
        Err(_) => false,
    }
}

fn is_valid_cached_body_xml(
    path: &Path,
    spec: &TargetSpec,
    item: &CatalogItem,
    expected_serial: &str,
    check_meta: bool,
    eff_verified_by_catalog: bool,
) -> bool {
    if !is_valid_cached_file(path) {
        return false;
    }
    // 카탈로그로 `eff` 불변이 확인되지 않았는데 `item.eff` 가 있으면, 본문 XML 안에 실제로
    // 일치하는 날짜 태그가 있을 때만 캐시를 신뢰한다 (#767).
    let require_xml_date = check_meta && !item.eff.is_empty() && !eff_verified_by_catalog;
    match std::fs::read(path) {
        Ok(data) => matches!(
            validate_body_xml_with_date_policy(
                &data,
                spec,
                item,
                expected_serial,
                check_meta,
                require_xml_date,
            ),
            XmlVerdict::Valid
        ),
        Err(_) => false,
    }
}

fn read_valid_body_xml_sha256(
    path: &Path,
    spec: &TargetSpec,
    item: &CatalogItem,
    expected_serial: &str,
    check_meta: bool,
) -> Result<Option<(u64, String)>> {
    if !is_valid_cached_file(path) {
        return Ok(None);
    }
    let raw = match std::fs::read(path) {
        Ok(b) => b,
        Err(_) => return Ok(None),
    };
    if !matches!(
        validate_body_xml(&raw, spec, item, expected_serial, check_meta),
        XmlVerdict::Valid
    ) {
        return Ok(None);
    }
    let bytes = raw.len() as u64;
    let mut hasher = Sha256::new();
    hasher.update(&raw);
    Ok(Some((bytes, hex::encode(hasher.finalize()))))
}

enum FetchError {
    Unavailable(String),
    Fatal(String),
}

/// 응답 본문 크기 상한. 목록·본문 XML 은 수 MB 를 넘지 않는다 (#767).
const MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

fn retry_after_secs(resp: &reqwest::Response) -> Option<f64> {
    let raw = resp.headers().get(reqwest::header::RETRY_AFTER)?;
    parse_retry_after(raw.to_str().ok()?, chrono::Utc::now())
}

/// `Retry-After` 는 초 수(delay-seconds) 또는 HTTP-date 두 형태다(RFC 9110 §10.2.3).
/// 날짜 형태를 못 읽으면 서버가 알려 준 대기 시간을 버리고 짧은 지수 백오프로
/// 재시도하게 되므로, 수신 측이 파싱해야 하는 세 날짜 표기를 모두 받는다 (#814).
fn parse_retry_after(raw: &str, now: chrono::DateTime<chrono::Utc>) -> Option<f64> {
    let raw = raw.trim();
    if let Ok(secs) = raw.parse::<f64>() {
        return Some(secs).filter(|v| v.is_finite() && *v >= 0.0);
    }
    let when = parse_http_date(raw)?;
    let delta = when.signed_duration_since(now).num_milliseconds() as f64 / 1000.0;
    Some(delta.max(0.0))
}

fn parse_http_date(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    // IMF-fixdate: `Sun, 06 Nov 1994 08:49:37 GMT`
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    // RFC 850: `Sunday, 06-Nov-94 08:49:37 GMT` (2자리 연도는 1970~2069 로 본다)
    // asctime: `Sun Nov  6 08:49:37 1994`
    for fmt in ["%A, %d-%b-%y %H:%M:%S GMT", "%a %b %e %H:%M:%S %Y"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(raw, fmt) {
            return Some(naive.and_utc());
        }
    }
    None
}

/// 본문을 상한까지만 읽는다. 상한을 넘기면 받는 도중에 멈춘다 (#767).
async fn read_capped_body(mut resp: reqwest::Response) -> std::result::Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length() {
        if len as usize > MAX_RESPONSE_BYTES {
            return Err(format!(
                "response declares {len} bytes (limit {MAX_RESPONSE_BYTES})"
            ));
        }
    }
    let mut out: Vec<u8> = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if out.len() + chunk.len() > MAX_RESPONSE_BYTES {
                    return Err(format!("response exceeds {MAX_RESPONSE_BYTES} bytes"));
                }
                out.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => return Err(redact_oc(&e.to_string())),
        }
    }
    Ok(out)
}

/// 본문 요청에만 거는 요청 단위 타임아웃 (#119). `lsStmd` 는 1MB 본문이 57초 걸리는
/// 응답이 있어 기본 30초(main.rs 클라이언트 설정, 수정 금지)로는 받지 못하고
/// 드리프트 판정 자체가 안 된다. 목록 호출은 `None`(기존 동작).
fn body_request_timeout(spec: &TargetSpec) -> Option<Duration> {
    match spec.dir_name {
        "lsStmd" => Some(Duration::from_secs(120)),
        _ => None,
    }
}

/// 본문 수집 시 ill-formed 응답의 수리 재시도 문맥 (`baiPvcs` bare `&`, #119).
struct BodyRepair<'a> {
    spec: &'a TargetSpec,
    item: &'a CatalogItem,
    expected_serial: &'a str,
}

async fn fetch_xml_url(
    client: &Client,
    limiter: &RateLimiter,
    url: &str,
    shutdown: &AtomicBool,
    request_timeout: Option<Duration>,
    repair: Option<&BodyRepair<'_>>,
) -> std::result::Result<Vec<u8>, FetchError> {
    let safe_url = redact_oc(url);
    let mut last_err = String::new();
    for attempt in 0..MAX_RETRIES {
        if shutdown.load(Ordering::Relaxed) {
            return Err(FetchError::Fatal("shutdown requested".to_string()));
        }
        limiter.acquire().await;
        if shutdown.load(Ordering::Relaxed) {
            return Err(FetchError::Fatal("shutdown requested".to_string()));
        }
        let mut retry_after: Option<f64> = None;
        let mut req = client.get(url);
        if let Some(t) = request_timeout {
            req = req.timeout(t);
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    // 429 는 서버가 알려 준 대기 시간을 따른다 (#767).
                    retry_after = retry_after_secs(&resp);
                    last_err = match retry_after {
                        Some(w) => format!("HTTP 429 (retry-after {w:.0}s)"),
                        None => "HTTP 429".to_string(),
                    };
                } else if !status.is_success() {
                    last_err = format!("HTTP {status}");
                } else {
                    match read_capped_body(resp).await {
                        Ok(bytes) => match validate_xml(&bytes) {
                            XmlVerdict::Valid => return Ok(bytes),
                            XmlVerdict::Unavailable(msg) => {
                                return Err(FetchError::Unavailable(msg));
                            }
                            XmlVerdict::ApiError(msg) => {
                                return Err(FetchError::Fatal(msg));
                            }
                            XmlVerdict::HtmlError(msg) => last_err = msg,
                            XmlVerdict::Invalid(msg) => {
                                // baiPvcs 본문 텍스트의 bare `&` 는 이스케이프 재파싱이
                                // validate_body_xml(check_meta=true) Valid 일 때만 수용한다 (#119).
                                // 원본 ill-formed 를 본문 파일에 쓰면 하위 파서가 깨진다.
                                if let Some(fixed) = repair.and_then(|r| {
                                    repair_bai_pvcs_body(&bytes, r.spec, r.item, r.expected_serial)
                                }) {
                                    return Ok(fixed);
                                }
                                last_err = msg;
                            }
                        },
                        Err(e) => last_err = e,
                    }
                }
            }
            Err(e) => last_err = redact_oc(&e.to_string()),
        }
        if shutdown.load(Ordering::Relaxed) {
            return Err(FetchError::Fatal("shutdown requested".to_string()));
        }
        if attempt + 1 < MAX_RETRIES {
            let backoff = retry_after
                .unwrap_or_else(|| 2.0_f64.powi(attempt as i32) * 1.5)
                .min(MAX_BACKOFF_SECS);
            tokio::time::sleep(Duration::from_secs_f64(backoff)).await;
        }
    }
    Err(FetchError::Fatal(format!(
        "failed after {MAX_RETRIES} attempts for {safe_url}: {last_err}"
    )))
}

fn build_list_url(base_url: &str, spec: &TargetSpec, oc: &str, page: usize) -> Result<String> {
    let base = base_url.trim_end_matches('/');
    let mut url = Url::parse(&format!("{base}/lawSearch.do"))?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("OC", oc);
        qp.append_pair("target", spec.api_target);
        qp.append_pair("type", "XML");
        qp.append_pair("display", &DISPLAY.to_string());
        qp.append_pair("page", &page.to_string());
        for &(k, v) in spec.list_extra_params {
            qp.append_pair(k, v);
        }
    }
    Ok(url.to_string())
}

fn resolve_body_param_value<'a>(spec: &TargetSpec, item: &'a CatalogItem) -> &'a str {
    if let Some(id) = item.body_id.as_deref().filter(|s| !s.is_empty()) {
        return id;
    }
    if matches!(
        spec.serial_spec,
        crate::targets::SerialSpec::TagWithEff { .. }
    ) && !item.eff.is_empty()
    {
        if let Some(prefix) = item.serial.strip_suffix(&item.eff) {
            if let Some(base) = prefix.strip_suffix('_') {
                if !base.is_empty() {
                    return base;
                }
            }
        }
    }
    &item.serial
}

fn build_body_url(base_url: &str, spec: &TargetSpec, oc: &str, item: &CatalogItem) -> Result<String> {
    let base = base_url.trim_end_matches('/');
    let mut url = Url::parse(&format!("{base}/{}", spec.body_endpoint))?;
    {
        let mut qp = url.query_pairs_mut();
        qp.append_pair("OC", oc);
        qp.append_pair("target", spec.api_target);
        qp.append_pair(spec.body_param, resolve_body_param_value(spec, item));
        qp.append_pair("type", "XML");
        for &(k, v) in spec.body_extra_params {
            qp.append_pair(k, v);
        }
        if spec.body_efyd_from_eff && !item.eff.is_empty() {
            qp.append_pair("efYd", &item.eff);
        }
    }
    Ok(url.to_string())
}

fn page_path(list_dir: &Path, page: usize) -> PathBuf {
    list_dir.join(format!("page_{page:05}.xml"))
}

fn load_or_reuse_page(list_dir: &Path, reuse_list_dir: Option<&Path>, page: usize) -> Option<Vec<u8>> {
    let dst = page_path(list_dir, page);
    if is_valid_cached_xml(&dst) {
        return std::fs::read(&dst).ok();
    }
    if let Some(rl) = reuse_list_dir {
        let src = page_path(rl, page);
        if is_valid_cached_xml(&src) && hardlink_or_copy(&src, &dst).is_ok() {
            return std::fs::read(&dst).ok();
        }
    }
    None
}

/// `totalCnt` 와 `limit` 으로 받을 페이지 수를 정한다 (#910).
///
/// - `usize::MAX` 근처의 `totalCnt` 에서 덧셈이 넘치지 않도록 `div_ceil` 을 쓴다.
/// - 무제한(`limit == 0`)이라도 페이지 수에 상한을 둔다. 상한을 넘기면 페이지 파일을 무한히 쓰거나
///   항목을 메모리에 쌓지 않고 명시적 오류로 멈춘다.
fn list_page_count(total_cnt: usize, limit: usize) -> Result<usize> {
    let raw = total_cnt.div_ceil(DISPLAY).max(1);
    let pages = if limit > 0 {
        raw.min(limit.div_ceil(DISPLAY).max(1))
    } else {
        raw
    };
    if pages > MAX_LIST_PAGES {
        return Err(anyhow!(
            "list needs {pages} pages (totalCnt={total_cnt}, display={DISPLAY}), exceeding limit {MAX_LIST_PAGES} pages"
        ));
    }
    Ok(pages)
}

/// upstream 목록 응답 안에서 같은 행이 그대로 반복된 경우 (#14).
///
/// 허용 범위는 의도적으로 좁다: 같은 페이지 안에서 첫 행과 모든 카탈로그
/// 필드가 완전히 동일한 중복 행만 upstream 행 중복으로 본다(인접 여부 무관).
/// 이런 중복은 페이지 사이 offset 이동으로 만들 수 없고, 모든 페이지가 같은
/// `totalCnt` 를 보고하며 raw 행 수가 `totalCnt` 와 정확히 일치하면
/// `totalCnt` 가 중복 행까지 센 값이라는 뜻이라 distinct serial 집합은
/// 빠짐없이 열거된 것이다. 다른 페이지에서 재등장하는 중복은 동일하더라도
/// 수집 중 목록이 이동해 다른 항목이 밀려 나간 경우와 구분할 수 없어 거부한다.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IdenticalDuplicate {
    serial: String,
    page: usize,
    /// 페이지 안 1-based 위치.
    position: usize,
}

/// 같은 페이지 안에서 serial 은 같고 메타 필드가 다른 초과 행 (#14).
/// 첫 행(first)을 유지하고 이 초과 행을 버린 기록이다.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MetadataDifferingDuplicate {
    serial: String,
    page: usize,
    /// 페이지 안 1-based 위치.
    position: usize,
    /// 첫 행과 다른 CatalogItem 필드 이름(고정 순서).
    fields: Vec<&'static str>,
}

/// 첫 행과 초과 행의 CatalogItem 필드 중 다른 것을 고정 순서로 돌려준다.
fn differing_metadata_fields(first: &CatalogItem, other: &CatalogItem) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if first.body_id != other.body_id {
        fields.push("body_id");
    }
    if first.law_id != other.law_id {
        fields.push("law_id");
    }
    if first.name != other.name {
        fields.push("name");
    }
    if first.kind != other.kind {
        fields.push("kind");
    }
    if first.eff != other.eff {
        fields.push("eff");
    }
    if first.source != other.source {
        fields.push("source");
    }
    if first.detail_link != other.detail_link {
        fields.push("detail_link");
    }
    if first.org_name != other.org_name {
        fields.push("org_name");
    }
    if first.org_code != other.org_code {
        fields.push("org_code");
    }
    if first.evt_kind != other.evt_kind {
        fields.push("evt_kind");
    }
    if first.evt_kind_code != other.evt_kind_code {
        fields.push("evt_kind_code");
    }
    fields
}

#[derive(Debug)]
struct ReassembledList {
    items: Vec<CatalogItem>,
    raw_total: usize,
    page_counts: HashMap<usize, usize>,
    duplicate_replay_page: Option<usize>,
    identical_same_page_duplicates: Vec<IdenticalDuplicate>,
    metadata_differing_duplicates: Vec<MetadataDifferingDuplicate>,
    /// 페이지를 넘어 재등장해 허용할 수 없는 중복 수.
    unallowable_duplicates: usize,
    first_unallowable_duplicate: Option<IdenticalDuplicate>,
}

/// 이름이 공백·가운뎃점(`·`·`ㆍ`) 표기만 다른 변형인지 판정한다 (#14).
/// 정규화 결과가 비어 있거나 원문이 같으면 변형이 아니다(fail-closed).
fn name_variant_equivalent(first: &str, other: &str) -> bool {
    if first == other {
        return false;
    }
    let norm = |v: &str| -> String {
        v.chars()
            .filter(|c| !c.is_whitespace() && *c != '·' && *c != 'ㆍ')
            .collect()
    };
    let (a, b) = (norm(first), norm(other));
    !a.is_empty() && a == b
}

/// opt-in 타깃의 페이지 횡단 메타 상이 중복 허용 조건 (#14).
///
/// 목록 이동(offset shift) 서명은 완전 동일 행의 횡단 재등장이며 그 경우는
/// 종전대로 unallowable 이다. 이름 표기 변형 행은 상류 카탈로그에 실제로
/// 따로 세어진 행(totalCnt 회계에 포함)이라, 아래를 모두 만족할 때만
/// 첫 행을 유지하고 초과 행을 `metadata_differing_duplicates` 에 기록해
/// 버린다. 기록과 회계식(`items + 중복 == totalCnt`)이 침묵 누락을 막는다.
///
/// - 상이 필드가 `name` 을 포함하고 `name`·`kind` 부분집합이어야 한다.
///   `eff`·`law_id` 등 다른 필드가 다르면 어느 쪽이 참인지 알 수 없어 거부한다.
/// - 이름은 공백·가운뎃점 표기만 달라야 한다([`name_variant_equivalent`]).
fn cross_page_name_variant_allowed(
    first: &CatalogItem,
    other: &CatalogItem,
    differing: &[&'static str],
) -> bool {
    differing.contains(&"name")
        && differing.iter().all(|f| matches!(*f, "name" | "kind"))
        && name_variant_equivalent(&first.name, &other.name)
}

/// 페이지 순서대로 재조립하며 serial 기준으로 중복을 분류한다.
///
/// - 같은 페이지 안에서 첫 행과 CatalogItem 전 필드가 완전히 동일한 중복 행은
///   인접 여부와 무관하게 dedupe 한다 (#14).
/// - `allow_metadata_differing_duplicates` 가 켜진 opt-in 타깃(lstrm·lsAbrv)에서는
///   같은 페이지 안 serial 동일·메타 상이 초과 행을 버리고 첫 행을 유지한다 (#14).
/// - opt-in 타깃의 페이지 횡단 메타 상이 중복은 이름 표기 변형일 때만 허용한다
///   ([`cross_page_name_variant_allowed`]). lstrm 목록은 이름순이라 띄어쓰기·가운뎃점
///   변형 행(예: `2차 피해`/`2차피해`)이 페이지 경계를 넘어 재등장하며, 2026-12-31
///   스냅샷 실측으로 횡단 중복 139건 전건이 이 형태였다(최대 10페이지 거리).
/// - 그 밖의 메타 상이 중복(비 opt-in, 이름 변형이 아닌 횡단)은 어느 쪽이 참인지
///   알 수 없어 즉시 거부한다 (#767).
/// - 페이지를 넘어 재등장한 완전 동일 중복은 이동 서명과 같아 unallowable 로 센다.
///
/// 허용 여부의 최종 판정은 [`validate_reassembled_list`] 가 한다.
fn reassemble_list_pages(
    dir_name: &str,
    pages: usize,
    mut page_items_map: HashMap<usize, Vec<CatalogItem>>,
    allow_metadata_differing_duplicates: bool,
) -> Result<ReassembledList> {
    // serial -> (첫 행, 첫 페이지, 관측한 모든 행). 변형 중복으로 기록된 행이
    // 다른 페이지에서 바이트 동일하게 재등장하면 이동 서명이므로, 첫 행만이
    // 아니라 관측 행 전체와 동일성을 대조한다.
    let mut seen: HashMap<String, (CatalogItem, usize, Vec<(usize, CatalogItem)>)> =
        HashMap::new();
    let mut items = Vec::new();
    let mut raw_total = 0usize;
    let mut page_counts: HashMap<usize, usize> = HashMap::new();
    let mut duplicate_replay_page: Option<usize> = None;
    let mut identical_same_page_duplicates = Vec::new();
    let mut metadata_differing_duplicates = Vec::new();
    let mut unallowable_duplicates = 0usize;
    let mut first_unallowable_duplicate = None;
    for pg in 1..=pages {
        if let Some(pg_items) = page_items_map.remove(&pg) {
            let pg_len = pg_items.len();
            raw_total += pg_len;
            page_counts.insert(pg, pg_len);
            let mut new_on_page = 0usize;
            for (idx, it) in pg_items.into_iter().enumerate() {
                let position = idx + 1;
                if seen.contains_key(&it.serial) {
                    let (first, first_page, identical_cross_page) = {
                        let (first, first_page, observed) = seen.get(&it.serial).unwrap();
                        (
                            first.clone(),
                            *first_page,
                            observed
                                .iter()
                                .any(|(page, row)| *page != pg && row == &it),
                        )
                    };
                    let differing = differing_metadata_fields(&first, &it);
                    if identical_cross_page {
                        // 첫 행과 달라도(변형 기록 행과 동일) 다른 페이지에서 본
                        // 행과 바이트 동일하면 이동 서명이라 unallowable 이다.
                        unallowable_duplicates += 1;
                        if first_unallowable_duplicate.is_none() {
                            first_unallowable_duplicate = Some(IdenticalDuplicate {
                                serial: it.serial.clone(),
                                page: pg,
                                position,
                            });
                        }
                    } else if differing.is_empty() {
                        // 모든 필드가 완전히 동일한 중복: 같은 페이지 안이면 dedupe,
                        // 다른 페이지에서 재등장하면 허용하지 않는다.
                        if first_page == pg {
                            identical_same_page_duplicates.push(IdenticalDuplicate {
                                serial: it.serial.clone(),
                                page: pg,
                                position,
                            });
                        } else {
                            unallowable_duplicates += 1;
                            if first_unallowable_duplicate.is_none() {
                                first_unallowable_duplicate = Some(IdenticalDuplicate {
                                    serial: it.serial.clone(),
                                    page: pg,
                                    position,
                                });
                            }
                        }
                    } else if allow_metadata_differing_duplicates
                        && (first_page == pg
                            || cross_page_name_variant_allowed(&first, &it, &differing))
                    {
                        // opt-in 타깃의 같은 페이지 메타 상이 중복, 또는 이름 표기 변형인
                        // 페이지 횡단 중복: 첫 행 유지, 초과 행은 기록하고 버림.
                        metadata_differing_duplicates.push(MetadataDifferingDuplicate {
                            serial: it.serial.clone(),
                            page: pg,
                            position,
                            fields: differing,
                        });
                    } else {
                        // 비 opt-in 메타 상이 중복, 또는 이름 변형이 아닌 페이지 횡단 중복은 거부한다.
                        return Err(anyhow!(
                            "{} list has duplicate serial {} on page {pg} position {position} with different metadata from first row on page {first_page} (differing fields: {})",
                            dir_name,
                            it.serial,
                            differing.join(", ")
                        ));
                    }
                    seen.get_mut(&it.serial)
                        .unwrap()
                        .2
                        .push((pg, it.clone()));
                } else {
                    seen.insert(it.serial.clone(), (it.clone(), pg, vec![(pg, it.clone())]));
                    items.push(it.clone());
                    new_on_page += 1;
                }
            }
            if pg > 1 && pg_len > 0 && new_on_page == 0 && duplicate_replay_page.is_none() {
                duplicate_replay_page = Some(pg);
            }
        }
    }
    Ok(ReassembledList {
        items,
        raw_total,
        page_counts,
        duplicate_replay_page,
        identical_same_page_duplicates,
        metadata_differing_duplicates,
        unallowable_duplicates,
        first_unallowable_duplicate,
    })
}

/// 무제한 수집에서 목록이 `totalCnt` 와 정합한지 검증한다 (#767, #14).
///
/// 페이지 정합은 다음 둘 중 하나를 인정한다.
/// 1) 표준: 각 페이지가 `display` 개, 마지막 페이지만 잔여 개수.
/// 2) 단일 페이지 전량: page 1 이 `totalCnt` 전체를 담고 나머지 모든 페이지가 존재하며 0행.
///
/// raw 총량이 `totalCnt` 와 정확히 일치해야 하고,
/// `items + 같은 페이지 완전 동일 중복 + 메타 상이 중복 == totalCnt`, `unallowable == 0`
/// 회계식이 성립해야 하며, 설명되지 않는 부족분·초과분은 거부한다.
fn validate_reassembled_list(
    dir_name: &str,
    total_cnt: usize,
    pages: usize,
    display: usize,
    list: &ReassembledList,
) -> Result<()> {
    // 분산 수집에서 빠진 페이지·겹친 페이지·초과분을 모두 드러낸다 (#767).
    let standard_ok = (1..=pages).all(|pg| {
        let expected = if pg < pages {
            display
        } else {
            total_cnt.saturating_sub((pages - 1) * display)
        };
        list.page_counts.get(&pg).copied() == Some(expected)
    });
    let single_page_full_ok = list.page_counts.get(&1).copied() == Some(total_cnt)
        && (2..=pages).all(|pg| list.page_counts.get(&pg).copied() == Some(0));
    if !standard_ok && !single_page_full_ok {
        if list.page_counts.get(&1).copied() == Some(total_cnt) {
            // page 1 이 totalCnt 를 담았는데 단일 페이지 전량 가설이 깨진 경우를 먼저 알린다.
            for pg in 2..=pages {
                match list.page_counts.get(&pg).copied() {
                    None => {
                        return Err(anyhow!(
                            "{} list single-page-full variant rejected: page {pg} is missing (page 1 returned totalCnt={total_cnt}, pages={pages})",
                            dir_name
                        ));
                    }
                    Some(n) if n != 0 => {
                        return Err(anyhow!(
                            "{} list single-page-full variant rejected: page {pg} returned {n} items, expected 0 (page 1 returned totalCnt={total_cnt}, pages={pages})",
                            dir_name
                        ));
                    }
                    _ => {}
                }
            }
        }
        for pg in 1..=pages {
            let expected = if pg < pages {
                display
            } else {
                total_cnt.saturating_sub((pages - 1) * display)
            };
            let got = list.page_counts.get(&pg).copied();
            if got != Some(expected) {
                return Err(anyhow!(
                    "{} list page {pg} returned {:?} items, expected {expected} (totalCnt={total_cnt}, pages={pages})",
                    dir_name,
                    got
                ));
            }
        }
    }
    if list.raw_total != total_cnt {
        return Err(anyhow!(
            "{} list totalCnt mismatch: totalCnt={total_cnt} but collected {} raw items ({} unique items, {} identical same-page duplicates, {} metadata differing duplicates, {} unallowable duplicates)",
            dir_name,
            list.raw_total,
            list.items.len(),
            list.identical_same_page_duplicates.len(),
            list.metadata_differing_duplicates.len(),
            list.unallowable_duplicates
        ));
    }
    if list.unallowable_duplicates > 0
        || list.items.len()
            + list.identical_same_page_duplicates.len()
            + list.metadata_differing_duplicates.len()
            != total_cnt
    {
        let first = list
            .first_unallowable_duplicate
            .as_ref()
            .map(|d| format!("{} at page {} position {}", d.serial, d.page, d.position))
            .unwrap_or_else(|| "none".to_string());
        return Err(anyhow!(
            "{} list unique mismatch: totalCnt={total_cnt} but {} unique items ({} identical same-page duplicates deduped, {} metadata differing duplicates deduped, {} unallowable duplicates, first unallowable: {first}); accounting requires items + identical_same_page_duplicates + metadata_differing_duplicates == totalCnt and unallowable_duplicates == 0",
            dir_name,
            list.items.len(),
            list.identical_same_page_duplicates.len(),
            list.metadata_differing_duplicates.len(),
            list.unallowable_duplicates
        ));
    }
    if let Some(dup_pg) = list.duplicate_replay_page {
        return Err(anyhow!(
            "{} list page {dup_pg} returned 0 new unique items (duplicate page replay; unique={} / totalCnt={total_cnt})",
            dir_name,
            list.items.len()
        ));
    }
    Ok(())
}

/// 목록 수집 결과와 중복 분류를 함께 넘겨 status 에 남긴다 (#14).
#[derive(Debug)]
struct ListCollection {
    items: Vec<CatalogItem>,
    identical_same_page_duplicates: Vec<IdenticalDuplicate>,
    metadata_differing_duplicates: Vec<MetadataDifferingDuplicate>,
    unallowable_duplicates: usize,
}

/// status 에 실을 중복 serial 목록 상한. 개수는 항상 정확히 남기고 목록만
/// 절단해, 대량 중복에서도 status 가 비대해지지 않게 한다.
const MAX_STATUS_DUPLICATE_SERIALS: usize = 100;

impl ListCollection {
    fn duplicate_status_fields(&self) -> serde_json::Map<String, serde_json::Value> {
        let identical_serials: Vec<&str> = self
            .identical_same_page_duplicates
            .iter()
            .take(MAX_STATUS_DUPLICATE_SERIALS)
            .map(|d| d.serial.as_str())
            .collect();
        let identical_truncated = self.identical_same_page_duplicates.len() > MAX_STATUS_DUPLICATE_SERIALS;
        let metadata_serials: Vec<&str> = self
            .metadata_differing_duplicates
            .iter()
            .take(MAX_STATUS_DUPLICATE_SERIALS)
            .map(|d| d.serial.as_str())
            .collect();
        let metadata_truncated =
            self.metadata_differing_duplicates.len() > MAX_STATUS_DUPLICATE_SERIALS;
        let metadata_fields: Vec<serde_json::Value> = self
            .metadata_differing_duplicates
            .iter()
            .take(MAX_STATUS_DUPLICATE_SERIALS)
            .map(|d| {
                serde_json::json!({
                    "serial": d.serial,
                    "page": d.page,
                    "position": d.position,
                    "fields": &d.fields,
                })
            })
            .collect();
        let mut fields = serde_json::Map::new();
        fields.insert(
            "list_identical_same_page_duplicates".to_string(),
            serde_json::json!(self.identical_same_page_duplicates.len()),
        );
        fields.insert(
            "list_identical_same_page_duplicate_serials".to_string(),
            serde_json::json!(identical_serials),
        );
        fields.insert(
            "list_identical_same_page_duplicate_serials_truncated".to_string(),
            serde_json::json!(identical_truncated),
        );
        // 레거시 별칭: 기존 status 소비자 호환을 위해 같은 값을 그대로 유지한다.
        fields.insert(
            "list_identical_adjacent_duplicates".to_string(),
            serde_json::json!(self.identical_same_page_duplicates.len()),
        );
        fields.insert(
            "list_identical_adjacent_duplicate_serials".to_string(),
            serde_json::json!(identical_serials.clone()),
        );
        fields.insert(
            "list_identical_adjacent_duplicate_serials_truncated".to_string(),
            serde_json::json!(identical_truncated),
        );
        fields.insert(
            "list_metadata_differing_duplicates".to_string(),
            serde_json::json!(self.metadata_differing_duplicates.len()),
        );
        fields.insert(
            "list_metadata_differing_duplicate_serials".to_string(),
            serde_json::json!(metadata_serials),
        );
        fields.insert(
            "list_metadata_differing_duplicate_serials_truncated".to_string(),
            serde_json::json!(metadata_truncated),
        );
        fields.insert(
            "list_metadata_differing_duplicate_fields".to_string(),
            serde_json::json!(metadata_fields),
        );
        fields.insert(
            "list_unallowable_duplicates".to_string(),
            serde_json::json!(self.unallowable_duplicates),
        );
        fields
    }
}

async fn fetch_list_pages(
    client: &Client,
    limiter: &Arc<RateLimiter>,
    status: &Arc<StatusStore>,
    cfg: &FetchConfig,
    spec: &'static TargetSpec,
    list_dir: &Path,
    shutdown: &Arc<AtomicBool>,
) -> Result<ListCollection> {
    std::fs::create_dir_all(list_dir)?;
    // 이번 실행에서 원본 타깃의 목록 수집을 방금 마쳤을 때만 현재 스냅샷의 목록을 재사용한다.
    // 그렇지 않으면 `--reuse-from` 스냅샷의 같은 타깃 목록을 쓰고, 그것도 없으면 새로 받는다 (#767).
    let reuse_list_dir = spec.reuse_list_from.and_then(|rl| {
        let current = cfg.snapshot.join(rl).join("list");
        if completed_list_this_run(&current) {
            return Some(current);
        }
        cfg.reuse_from
            .as_ref()
            .map(|r| r.join(rl).join("list"))
            .filter(|d| d.is_dir())
    });

    if shutdown.load(Ordering::Relaxed) {
        let msg = format!("{} list collection interrupted before page 1", spec.dir_name);
        let _ = status
            .update(
                spec.dir_name,
                serde_json::json!({
                    "phase": "interrupted",
                    "interrupted": true,
                    "error": &msg,
                }),
            )
            .await;
        return Err(anyhow::Error::new(TargetRunError {
            message: msg,
            pure_interrupt: true,
            status_recorded: true,
        }));
    }

    // Page 1 first to discover totalCnt
    let (total_cnt, p1_items) =
        if let Some(b) = load_or_reuse_page(list_dir, reuse_list_dir.as_deref(), 1) {
            if let Ok(parsed) = parse_list_page_checked(&b, spec, 1) {
                parsed
            } else {
                let url = build_list_url(&cfg.base_url, spec, &cfg.oc, 1)?;
                let data = match fetch_xml_url(client, limiter, &url, shutdown, None, None).await {
                    Ok(d) => redact_list_xml_bytes(&d),
                    Err(_) if shutdown.load(Ordering::Relaxed) => {
                        let msg = format!("{} list collection interrupted on page 1", spec.dir_name);
                        let _ = status
                            .update(
                                spec.dir_name,
                                serde_json::json!({
                                    "phase": "interrupted",
                                    "interrupted": true,
                                    "error": &msg,
                                }),
                            )
                            .await;
                        return Err(anyhow::Error::new(TargetRunError {
                            message: msg,
                            pure_interrupt: true,
                            status_recorded: true,
                        }));
                    }
                    Err(FetchError::Unavailable(m)) => return Err(anyhow!("list page 1 unavailable: {m}")),
                    Err(FetchError::Fatal(m)) => return Err(anyhow!("list page 1 fatal: {m}")),
                };
                atomic_write(&page_path(list_dir, 1), &data)?;
                parse_list_page_checked(&data, spec, 1)?
            }
        } else {
            let url = build_list_url(&cfg.base_url, spec, &cfg.oc, 1)?;
            let data = match fetch_xml_url(client, limiter, &url, shutdown, None, None).await {
                Ok(d) => redact_list_xml_bytes(&d),
                Err(_) if shutdown.load(Ordering::Relaxed) => {
                    let msg = format!("{} list collection interrupted on page 1", spec.dir_name);
                    let _ = status
                        .update(
                            spec.dir_name,
                            serde_json::json!({
                                "phase": "interrupted",
                                "interrupted": true,
                                "error": &msg,
                            }),
                        )
                        .await;
                    return Err(anyhow::Error::new(TargetRunError {
                        message: msg,
                        pure_interrupt: true,
                        status_recorded: true,
                    }));
                }
                Err(FetchError::Unavailable(m)) => return Err(anyhow!("list page 1 unavailable: {m}")),
                Err(FetchError::Fatal(m)) => return Err(anyhow!("list page 1 fatal: {m}")),
            };
            atomic_write(&page_path(list_dir, 1), &data)?;
            parse_list_page_checked(&data, spec, 1)?
        };

    let pages = list_page_count(total_cnt, cfg.limit)?;

    println!(
        "[list] target={} totalCnt={} pages={} (display={})",
        spec.dir_name, total_cnt, pages, DISPLAY
    );
    status
        .update(
            spec.dir_name,
            serde_json::json!({
                "phase": "list",
                "total_cnt": total_cnt,
                "pages_done": 1,
                "pages_total": pages,
            }),
        )
        .await?;

    let mut page_items_map: HashMap<usize, Vec<CatalogItem>> = HashMap::new();
    page_items_map.insert(1, p1_items);

    let cached_pages = Arc::new(AtomicUsize::new(0));
    let done_pages = Arc::new(AtomicUsize::new(1));

    if pages > 1 {
        let sem = Arc::new(Semaphore::new(cfg.workers.max(1)));
        let mut join_set: JoinSet<Result<(usize, Vec<CatalogItem>, bool)>> = JoinSet::new();

        for pg in 2..=pages {
            if shutdown.load(Ordering::Relaxed) {
                break;
            }
            let permit = sem.clone().acquire_owned().await?;
            let client = client.clone();
            let limiter = limiter.clone();
            let shutdown = shutdown.clone();
            let oc = cfg.oc.clone();
            let base_url = cfg.base_url.clone();
            let list_dir = list_dir.to_path_buf();
            let reuse_list_dir = reuse_list_dir.clone();

            join_set.spawn(async move {
                let _permit = permit;
                if let Some(b) = load_or_reuse_page(&list_dir, reuse_list_dir.as_deref(), pg) {
                    if let Ok((pg_total, items)) = parse_list_page_checked(&b, spec, pg) {
                        if pg_total == total_cnt {
                            return Ok((pg, items, true));
                        }
                    }
                }
                let url = build_list_url(&base_url, spec, &oc, pg)?;
                let raw_data = fetch_xml_url(&client, &limiter, &url, &shutdown, None, None)
                    .await
                    .map_err(|e| match e {
                        FetchError::Unavailable(m) => {
                            anyhow!("{} list page {pg} unavailable: {m}", spec.dir_name)
                        }
                        FetchError::Fatal(m) => {
                            anyhow!("{} list page {pg} fatal: {m}", spec.dir_name)
                        }
                    })?;
                let data = redact_list_xml_bytes(&raw_data);
                atomic_write(&page_path(&list_dir, pg), &data)?;
                let (pg_total, items) = parse_list_page_checked(&data, spec, pg)?;
                if pg_total != total_cnt {
                    return Err(anyhow!(
                        "{} list page {pg} totalCnt mismatch with page 1: expected {total_cnt}, got {pg_total}",
                        spec.dir_name
                    ));
                }
                Ok((pg, items, false))
            });
        }

        let mut first_err: Option<anyhow::Error> = None;
        while let Some(res) = join_set.join_next().await {
            match res {
                Ok(Ok((pg, items, hit))) => {
                    if hit {
                        cached_pages.fetch_add(1, Ordering::Relaxed);
                    }
                    page_items_map.insert(pg, items);
                    let d = done_pages.fetch_add(1, Ordering::Relaxed) + 1;
                    if d % 50 == 0 || d == pages {
                        let c = cached_pages.load(Ordering::Relaxed);
                        println!(
                            "[list] {}: {}/{} pages (cached={})",
                            spec.dir_name, d, pages, c
                        );
                        status
                            .update(
                                spec.dir_name,
                                serde_json::json!({
                                    "phase": "list",
                                    "total_cnt": total_cnt,
                                    "pages_done": d,
                                    "pages_total": pages,
                                    "cached_pages": c,
                                }),
                            )
                            .await
                            .map_err(|e| anyhow!("status update failed: {e}"))?;
                    }
                }
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(anyhow!("list task join error: {e}"));
                    }
                }
            }
        }
        if let Some(e) = first_err {
            if shutdown.load(Ordering::Relaxed) {
                let msg = format!(
                    "{} list collection interrupted ({} pages of {} before shutdown)",
                    spec.dir_name,
                    page_items_map.len(),
                    pages
                );
                let _ = status
                    .update(
                        spec.dir_name,
                        serde_json::json!({
                            "phase": "interrupted",
                            "total_cnt": total_cnt,
                            "pages_done": page_items_map.len(),
                            "pages_total": pages,
                            "interrupted": true,
                            "error": &msg,
                        }),
                    )
                    .await;
                return Err(anyhow::Error::new(TargetRunError {
                    message: msg,
                    pure_interrupt: true,
                    status_recorded: true,
                }));
            }
            return Err(e);
        }
    }

    // 중단되면 부분 목록을 catalog 로 쓰지 않는다 (#767).
    if shutdown.load(Ordering::Relaxed) {
        let msg = format!(
            "{} list collection interrupted ({} pages of {} before shutdown)",
            spec.dir_name,
            page_items_map.len(),
            pages
        );
        let _ = status
            .update(
                spec.dir_name,
                serde_json::json!({
                    "phase": "interrupted",
                    "total_cnt": total_cnt,
                    "pages_done": page_items_map.len(),
                    "pages_total": pages,
                    "interrupted": true,
                    "error": &msg,
                }),
            )
            .await;
        return Err(anyhow::Error::new(TargetRunError {
            message: msg,
            pure_interrupt: true,
            status_recorded: true,
        }));
    }

    // Reassemble in deterministic page order and deduplicate by serial.
    // 같은 페이지 완전 동일 중복과 (opt-in 타깃 한정) 같은 페이지 메타 상이 중복만 허용하고
    // 나머지 중복은 거부한다 (#14).
    let list = reassemble_list_pages(
        spec.dir_name,
        pages,
        page_items_map,
        spec.allow_metadata_differing_duplicates,
    )?;
    if cfg.limit == 0 {
        validate_reassembled_list(spec.dir_name, total_cnt, pages, DISPLAY, &list)?;
    }
    for dup in list
        .identical_same_page_duplicates
        .iter()
        .take(MAX_STATUS_DUPLICATE_SERIALS)
    {
        println!(
            "[list] WARNING target={} identical same-page duplicate serial={} page={} position={} deduped (totalCnt={} counts the duplicate row)",
            spec.dir_name, dup.serial, dup.page, dup.position, total_cnt
        );
    }
    if list.identical_same_page_duplicates.len() > MAX_STATUS_DUPLICATE_SERIALS {
        println!(
            "[list] WARNING target={} {} more identical same-page duplicates deduped (log truncated)",
            spec.dir_name,
            list.identical_same_page_duplicates.len() - MAX_STATUS_DUPLICATE_SERIALS
        );
    }
    for dup in list
        .metadata_differing_duplicates
        .iter()
        .take(MAX_STATUS_DUPLICATE_SERIALS)
    {
        println!(
            "[list] WARNING target={} metadata differing duplicate serial={} page={} position={} differing_fields=[{}] first row kept (totalCnt={} counts the excess row)",
            spec.dir_name,
            dup.serial,
            dup.page,
            dup.position,
            dup.fields.join(", "),
            total_cnt
        );
    }
    if list.metadata_differing_duplicates.len() > MAX_STATUS_DUPLICATE_SERIALS {
        println!(
            "[list] WARNING target={} {} more metadata differing duplicates deduped (log truncated)",
            spec.dir_name,
            list.metadata_differing_duplicates.len() - MAX_STATUS_DUPLICATE_SERIALS
        );
    }
    if cfg.limit > 0 && list.unallowable_duplicates > 0 {
        // 제한 수집은 totalCnt 정합 검증을 하지 않으므로 중복을 숨기지 않고 남긴다.
        println!(
            "[list] WARNING target={} {} unallowable duplicates deduped without totalCnt validation (limit={})",
            spec.dir_name, list.unallowable_duplicates, cfg.limit
        );
    }
    if cfg.limit > 0 && !list.metadata_differing_duplicates.is_empty() {
        // 제한 수집은 totalCnt 정합 검증을 하지 않으므로 메타 상이 중복도 숨기지 않고 남긴다.
        println!(
            "[list] WARNING target={} {} metadata differing duplicates deduped without totalCnt validation (limit={})",
            spec.dir_name,
            list.metadata_differing_duplicates.len(),
            cfg.limit
        );
    }
    println!(
        "[list] {}: unique items={} identical_same_page_duplicates={} metadata_differing_duplicates={} (reused_pages={})",
        spec.dir_name,
        list.items.len(),
        list.identical_same_page_duplicates.len(),
        list.metadata_differing_duplicates.len(),
        cached_pages.load(Ordering::Relaxed)
    );
    mark_list_completed_this_run(list_dir);
    Ok(ListCollection {
        items: list.items,
        identical_same_page_duplicates: list.identical_same_page_duplicates,
        metadata_differing_duplicates: list.metadata_differing_duplicates,
        unallowable_duplicates: list.unallowable_duplicates,
    })
}

fn load_derived_items(
    snapshot: &Path,
    source_dir: &str,
    key_field: KeyField,
    limit: usize,
) -> Result<Vec<CatalogItem>> {
    let cat_path = snapshot.join(source_dir).join("catalog.jsonl");
    if !cat_path.exists() {
        return Err(anyhow!(
            "missing source catalog {} (run target '{}' first)",
            cat_path.display(),
            source_dir
        ));
    }
    let lines = read_jsonl(&cat_path)?;
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut items = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let src: CatalogItem = serde_json::from_str(line).with_context(|| {
            format!("{} line {} is not a catalog item", cat_path.display(), idx + 1)
        })?;
        let key = match key_field {
            KeyField::Serial => src.serial.clone(),
            KeyField::LawId => src.law_id.clone(),
        };
        if key.is_empty() {
            // 빈 키를 조용히 건너뛰면 파생 목록에서 항목이 소리 없이 빠진다 (#767).
            return Err(anyhow!(
                "{} line {} has an empty {} key",
                cat_path.display(),
                idx + 1,
                match key_field {
                    KeyField::Serial => "serial",
                    KeyField::LawId => "law_id",
                }
            ));
        }
        if !is_safe_serial(&key) {
            return Err(anyhow!(
                "unsafe derived serial '{}' in {}",
                key,
                cat_path.display()
            ));
        }
        if let Some(prev_eff) = seen.get(&key) {
            if prev_eff != &src.eff {
                // 같은 키의 시행일이 다르면 첫 항목만 쓰면 어느 판본인지 알 수 없다 (#767).
                return Err(anyhow!(
                    "{} has duplicate key '{}' with different eff ('{}' vs '{}')",
                    cat_path.display(),
                    key,
                    prev_eff,
                    src.eff
                ));
            }
            continue;
        }
        seen.insert(key.clone(), src.eff.clone());
        items.push(CatalogItem {
            serial: key,
            body_id: if matches!(key_field, KeyField::Serial) {
                src.body_id
            } else {
                None
            },
            law_id: src.law_id,
            name: src.name,
            kind: src.kind,
            eff: src.eff,
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        });
        if limit > 0 && items.len() >= limit {
            break;
        }
    }
    Ok(items)
}

fn write_catalog(out_dir: &Path, items: &[CatalogItem]) -> Result<()> {
    let cat_path = out_dir.join("catalog.jsonl");
    let mut buf: Vec<u8> = Vec::new();
    for it in items {
        serde_json::to_writer(&mut buf, it)?;
        buf.push(b'\n');
    }
    atomic_write(&cat_path, &buf)
}

fn is_nts_body_item(cfg: &FetchConfig, spec: &TargetSpec, it: &CatalogItem) -> bool {
    if !cfg.include_nts {
        return false;
    }
    if matches!(spec.nts_mode, NtsMode::CgmExpcBody { .. }) {
        return true;
    }
    matches!(spec.nts_mode, NtsMode::PrecFallback)
        && !spec.skip_sources.is_empty()
        && it
            .source
            .as_deref()
            .is_some_and(|src| spec.skip_sources.contains(&src))
}

fn item_route(cfg: &FetchConfig, spec: &TargetSpec, it: &CatalogItem) -> &'static str {
    if is_nts_body_item(cfg, spec, it) {
        ROUTE_NTS
    } else {
        ROUTE_LAW
    }
}

/// 카탈로그에 남은 법령 중 지금도 본문이 없고 unavailable 인 것만 남기도록 unavailable.jsonl 을 다시 쓴다 (#915).
/// - 본문을 다시 확보한 법령(재사용·수집 성공)의 옛 줄을 지운다(감사의 "본문과 unavailable 양쪽" 오류 방지).
/// - 시행일·라우트가 바뀐 옛 줄은 지워 같은 serial 줄이 쌓이지 않게 한다.
/// - 카탈로그에서 빠진 법령의 줄도 지운다.
fn finalize_unavailable<F>(
    path: &Path,
    items: &[CatalogItem],
    body_dir: &Path,
    route_of: F,
) -> Result<usize>
where
    F: Fn(&CatalogItem) -> &'static str,
{
    if !path.exists() {
        return Ok(0);
    }
    let lines = read_jsonl(path)?;
    let by_serial: HashMap<&str, &CatalogItem> =
        items.iter().map(|it| (it.serial.as_str(), it)).collect();
    // serial 별로 가장 잘 맞는 줄 하나만 남긴다(정확한 시행일 > 와일드카드).
    // BTreeMap: 다시 쓴 줄 순서를 실행마다 같게 한다 (#915 리뷰 후속).
    let mut kept: BTreeMap<String, (u8, String)> = BTreeMap::new();
    for (idx, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let v: serde_json::Value = serde_json::from_str(line).with_context(|| {
            format!("{} line {} is not JSON", path.display(), idx + 1)
        })?;
        let Some(serial) = v.get("serial").and_then(|x| x.as_str()) else {
            continue;
        };
        let Some(it) = by_serial.get(serial) else {
            continue;
        };
        let eff = v.get("eff").and_then(|x| x.as_str()).unwrap_or("*");
        let exact = eff == it.eff;
        let wildcard = eff == "*";
        if !exact && !wildcard {
            continue;
        }
        let route = v.get("route").and_then(|x| x.as_str()).unwrap_or(ROUTE_LAW);
        if route != route_of(it) {
            continue;
        }
        let body = safe_body_path(body_dir, serial)?;
        if std::fs::metadata(&body).map(|m| m.len() > 0).unwrap_or(false) {
            continue;
        }
        let score = if exact { 2 } else { 1 };
        match kept.get(serial) {
            Some((prev, _)) if *prev > score => {}
            _ => {
                kept.insert(serial.to_string(), (score, line.clone()));
            }
        }
    }
    let mut buf: Vec<u8> = Vec::new();
    let mut n = 0usize;
    for (_, (_, line)) in kept {
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        n += 1;
    }
    if n == 0 {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    } else {
        atomic_write(path, &buf)?;
    }
    Ok(n)
}

/// 카탈로그에서 빠진 법령의 본문 파일을 지운다 (#915).
/// `--limit` 재실행·원본 목록 축소 뒤 옛 본문이 남아 감사 오류가 나지 않게 한다.
fn prune_stale_bodies(body_dir: &Path, items: &[CatalogItem]) -> Result<usize> {
    // 긴 serial 은 해시 파일명으로 저장되므로 파일명 집합으로 대조한다.
    let expected: HashSet<String> = items.iter().map(|it| body_file_name(&it.serial)).collect();
    let rd = match std::fs::read_dir(body_dir) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    let mut removed = 0usize;
    for e in rd.flatten() {
        let p = e.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
        if !meta.is_file() {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".xml") {
            continue;
        }
        if expected.contains(&name) {
            continue;
        }
        std::fs::remove_file(&p).with_context(|| format!("remove stale body {}", p.display()))?;
        removed += 1;
    }
    Ok(removed)
}

fn write_manifest(
    out_dir: &Path,
    body_dir: &Path,
    cfg: &FetchConfig,
    spec: &TargetSpec,
    items: &[CatalogItem],
) -> Result<usize> {
    let manifest_path = out_dir.join("manifest.jsonl");
    let mut written = 0usize;
    let mut buf: Vec<u8> = Vec::new();
    {
        for it in items {
            let dst = safe_body_path(body_dir, &it.serial)?;
            let exp_serial = resolve_body_param_value(spec, it);
            let check_meta = !is_nts_body_item(cfg, spec, it);
            let Some((bytes, sha256)) =
                read_valid_body_xml_sha256(&dst, spec, it, exp_serial, check_meta)?
            else {
                continue;
            };
            let rec = ManifestRecord {
                serial: &it.serial,
                law_id: &it.law_id,
                name: &it.name,
                kind: &it.kind,
                eff: &it.eff,
                source: &it.source,
                bytes,
                sha256,
            };
            serde_json::to_writer(&mut buf, &rec)?;
            buf.push(b'\n');
            written += 1;
        }
    }
    atomic_write(&manifest_path, &buf)?;
    Ok(written)
}

pub async fn run_target(
    client: &Client,
    limiter: &Arc<RateLimiter>,
    status: &Arc<StatusStore>,
    cfg: &FetchConfig,
    spec: &'static TargetSpec,
    shutdown: &Arc<AtomicBool>,
) -> Result<()> {
    let out_dir = cfg.snapshot.join(spec.dir_name);
    let body_dir = out_dir.join("body");
    std::fs::create_dir_all(&out_dir)?;
    // 같은 스냅샷에 두 수집 과정이 겹치면 status·catalog·본문 캐시 삭제가 서로를 덮어쓴다.
    // 스냅샷 디렉터리 단위 배타 잠금으로 전체 실행을 직렬화한다 (#911).
    // 잠금 대기는 종료 신호를 보며 블로킹 풀에서 한다: 동기 flock 으로 기다리면
    // SIGINT/SIGTERM 을 받아도 앞 프로세스가 끝날 때까지 종료하지 못하고,
    // 같은 스냅샷 동시 태스크에서는 Tokio 워커가 막힌다.
    let lock_path = cfg.snapshot.join(".fetch.lock");
    let shutdown_wait = shutdown.clone();
    let snapshot_lock = tokio::task::spawn_blocking(move || {
        crate::fsutil::lock_exclusive_file_cancellable(&lock_path, &shutdown_wait)
    })
    .await
    .map_err(|e| anyhow!("snapshot lock task: {e}"))??;
    let Some(_snapshot_lock) = snapshot_lock else {
        let msg = format!("target {} interrupted while waiting for snapshot lock", spec.dir_name);
        let _ = status
            .update(
                spec.dir_name,
                serde_json::json!({
                    "phase": "interrupted",
                    "interrupted": true,
                    "error": &msg,
                }),
            )
            .await;
        return Err(anyhow::Error::new(TargetRunError {
            message: msg,
            pure_interrupt: true,
            status_recorded: true,
        }));
    };

    if shutdown.load(Ordering::Relaxed) {
        let msg = format!("target {} interrupted before start", spec.dir_name);
        let _ = status
            .update(
                spec.dir_name,
                serde_json::json!({
                    "phase": "interrupted",
                    "interrupted": true,
                    "error": &msg,
                }),
            )
            .await;
        return Err(anyhow::Error::new(TargetRunError {
            message: msg,
            pure_interrupt: true,
            status_recorded: true,
        }));
    }

    // `write_catalog` 가 덮어쓰기 전에 기존 `catalog.jsonl` 의 `serial -> eff` 를 읽어 두어,
    // 본문 날짜 태그가 없는 타깃도 `eff` 가 그대로면 이어받기를 유지하고 바뀌었으면 무효화한다 (#767).
    let prior_snap_eff_map = if out_dir.join("catalog.jsonl").exists() {
        load_prev_eff_map(&out_dir)?
    } else {
        HashMap::new()
    };
    // 날짜 태그 없는 타깃의 본문 교체 감지용 이전 manifest 해시 (#814).
    let prior_snap_manifest = if body_has_date_tag(spec) {
        None
    } else {
        load_manifest_sha_map(&out_dir)?
    };

    let mut list_collection = match spec.mode {
        TargetMode::ListAndBody | TargetMode::ListOnly => {
            let list_dir = out_dir.join("list");
            fetch_list_pages(client, limiter, status, cfg, spec, &list_dir, shutdown).await?
        }
        TargetMode::DerivedBody {
            source_dir,
            key_field,
        } => {
            let derived = load_derived_items(&cfg.snapshot, source_dir, key_field, cfg.limit)?;
            println!(
                "[derived] target={} source={} unique_keys={}",
                spec.dir_name,
                source_dir,
                derived.len()
            );
            ListCollection {
                items: derived,
                identical_same_page_duplicates: Vec::new(),
                metadata_differing_duplicates: Vec::new(),
                unallowable_duplicates: 0,
            }
        }
    };
    let mut items = std::mem::take(&mut list_collection.items);

    if cfg.limit > 0 && items.len() > cfg.limit {
        items.truncate(cfg.limit);
    }

    write_catalog(&out_dir, &items)?;

    let is_nts_cgm = cfg.include_nts && matches!(spec.nts_mode, NtsMode::CgmExpcBody { .. });
    if (matches!(spec.mode, TargetMode::ListOnly) && !is_nts_cgm) || cfg.list_only_override {
        let mut payload = serde_json::json!({
            "phase": "done_list_only",
            "total": items.len(),
            "cached": items.len(),
        });
        if let Some(obj) = payload.as_object_mut() {
            obj.extend(list_collection.duplicate_status_fields());
        }
        status.update(spec.dir_name, payload).await?;
        println!(
            "[done] target={} list-only catalog={}",
            spec.dir_name,
            items.len()
        );
        return Ok(());
    }

    std::fs::create_dir_all(&body_dir)?;

    let unavail_path = out_dir.join("unavailable.jsonl");
    let known_unavail = load_unavailable(&unavail_path)?;

    let prev_target_dir = cfg
        .reuse_from
        .as_ref()
        .map(|r| r.join(spec.dir_name));
    let prev_body_dir = prev_target_dir.as_ref().map(|d| d.join("body"));
    let prev_eff_map = match prev_target_dir
        .as_ref()
        .filter(|d| d.join("catalog.jsonl").exists() && d.join("body").is_dir())
    {
        Some(d) => load_prev_eff_map(d)?,
        None => HashMap::new(),
    };
    let prev_manifest = match prev_target_dir.as_ref() {
        Some(d) if !body_has_date_tag(spec) && d.join("body").is_dir() => {
            load_manifest_sha_map(d)?
        }
        _ => None,
    };
    // 반복 증거 기반 결정적 결함 판정용 (#119): 이 실행이 failed.jsonl 을 덮어쓰기 전에
    // 같은 스냅샷과 reuse_from 의 과거 실패 기록을 읽어 둔다.
    let prior_failures = Arc::new(load_prior_failures(
        &out_dir,
        prev_target_dir.as_deref(),
    )?);

    let mut to_fetch = Vec::new();
    let mut nts_to_fetch = Vec::new();
    let mut cached_count = 0usize;
    let mut reused_count = 0usize;
    let mut nts_reused_staging = 0usize;
    let mut skipped_source = 0usize;
    let mut skipped_unavail = 0usize;

    let find_staged = |serial: &str| -> Option<PathBuf> {
        let root = cfg.nts_staging.as_ref()?;
        let p1 = safe_body_path(&root.join(spec.dir_name).join("body"), serial).ok()?;
        if std::fs::metadata(&p1).map(|m| m.len() >= 200).unwrap_or(false)
            && is_valid_cached_xml(&p1)
        {
            return Some(p1);
        }
        let p2 = safe_body_path(root, serial).ok()?;
        if std::fs::metadata(&p2).map(|m| m.len() >= 200).unwrap_or(false)
            && is_valid_cached_xml(&p2)
        {
            return Some(p2);
        }
        None
    };

    for it in &items {
        let dst = safe_body_path(&body_dir, &it.serial)?;
        let is_nts_prec_item = cfg.include_nts
            && matches!(spec.nts_mode, NtsMode::PrecFallback)
            && !spec.skip_sources.is_empty()
            && it
                .source
                .as_deref()
                .map(|src| spec.skip_sources.contains(&src))
                .unwrap_or(false);
        let check_meta = !(is_nts_prec_item || is_nts_cgm);
        let exp_serial = resolve_body_param_value(spec, it);
        let snap_eff_conflict = prior_snap_eff_map
            .get(&it.serial)
            .is_some_and(|prev_eff| prev_eff != &it.eff);
        let snap_eff_verified = !check_meta
            || it.eff.is_empty()
            || prior_snap_eff_map.get(&it.serial) == Some(&it.eff);
        if !snap_eff_conflict
            && (!check_meta || manifest_body_ok(&prior_snap_manifest, spec, it, exp_serial, &dst))
            && is_valid_cached_body_xml(
                &dst,
                spec,
                it,
                exp_serial,
                check_meta,
                snap_eff_verified,
            )
        {
            cached_count += 1;
            continue;
        }
        if dst.exists() {
            let _ = std::fs::remove_file(&dst);
        }

        if !is_nts_prec_item && !spec.skip_sources.is_empty() {
            if let Some(src) = it.source.as_deref() {
                if spec.skip_sources.contains(&src) {
                    skipped_source += 1;
                    continue;
                }
            }
        }
        // 변경 판정 근거(`eff`)가 비어 있으면(예: `lstrm`) 구 스냅샷을 재사용하지 않는다 (#588).
        if !it.eff.is_empty() {
            if let Some(pbd) = prev_body_dir.as_ref() {
                if prev_eff_map.get(&it.serial) == Some(&it.eff) {
                    let psrc = safe_body_path(pbd, &it.serial)?;
                    if (!check_meta || manifest_body_ok(&prev_manifest, spec, it, exp_serial, &psrc))
                        && is_valid_cached_body_xml(&psrc, spec, it, exp_serial, check_meta, true)
                        && hardlink_or_copy(&psrc, &dst).is_ok()
                    {
                        reused_count += 1;
                        continue;
                    }
                }
                let legacy_id = exp_serial;
                if legacy_id != it.serial && prev_eff_map.get(legacy_id) == Some(&it.eff) {
                    if let Ok(psrc) = safe_body_path(pbd, legacy_id) {
                        if (!check_meta
                            || manifest_body_ok(&prev_manifest, spec, it, exp_serial, &psrc))
                            && is_valid_cached_body_xml(
                                &psrc, spec, it, exp_serial, check_meta, true,
                            )
                            && hardlink_or_copy(&psrc, &dst).is_ok()
                        {
                            reused_count += 1;
                            continue;
                        }
                    }
                }
            }
        }
        if is_nts_prec_item || is_nts_cgm {
            if let Some(staged) = find_staged(&it.serial) {
                if is_valid_cached_body_xml(&staged, spec, it, exp_serial, false, true)
                    && hardlink_or_copy(&staged, &dst).is_ok()
                {
                    nts_reused_staging += 1;
                    continue;
                }
            }
        }
        // unavailable 검사는 `--reuse-from`·`--nts-staging` 재사용 뒤에 두어,
        // 나중에 스테이징 본문이나 모드 전환(`--include-nts`)·시행일 변경이 주어지면 복구되게 한다 (#767).
        let route = item_route(cfg, spec, it);
        if unavailable_hit(&known_unavail, &it.serial, &it.eff, route) {
            skipped_unavail += 1;
            continue;
        }
        if is_nts_prec_item || is_nts_cgm {
            nts_to_fetch.push(it.clone());
            continue;
        }
        to_fetch.push(it.clone());
    }
    let mut nts_truncated_count = 0usize;
    if cfg.nts_limit > 0 && nts_to_fetch.len() > cfg.nts_limit {
        nts_truncated_count = nts_to_fetch.len() - cfg.nts_limit;
        nts_to_fetch.truncate(cfg.nts_limit);
    }

    println!(
        "[body] target={} total={} already_cached={} reused_prev={} nts_reused_staging={} skipped_source={} known_unavail={} to_fetch={} nts_to_fetch={} rps={} workers={}",
        spec.dir_name,
        items.len(),
        cached_count,
        reused_count,
        nts_reused_staging,
        skipped_source,
        skipped_unavail,
        to_fetch.len(),
        nts_to_fetch.len(),
        cfg.rps,
        cfg.workers
    );
    let mut body_payload = serde_json::json!({
        "phase": "body",
        "total": items.len(),
        "cached": cached_count + reused_count + nts_reused_staging,
        "reused_prev": reused_count,
        "nts_reused_staging": nts_reused_staging,
        "to_fetch": to_fetch.len(),
        "nts_to_fetch": nts_to_fetch.len(),
        "skipped_source": skipped_source,
        "unavailable": skipped_unavail,
        "failed": 0,
    });
    let dup_status_fields = Arc::new(list_collection.duplicate_status_fields());
    if let Some(obj) = body_payload.as_object_mut() {
        obj.extend((*dup_status_fields).clone());
    }
    status.update(spec.dir_name, body_payload).await?;

    let t0 = Instant::now();
    let fetched = Arc::new(AtomicUsize::new(0));
    let unavail_now = Arc::new(AtomicUsize::new(0));
    let failed_vec: Arc<Mutex<Vec<FailRecord>>> = Arc::new(Mutex::new(Vec::new()));
    let unavail_file = Arc::new(Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&unavail_path)?,
    ));

    let total_to_fetch = to_fetch.len();
    if total_to_fetch > 0 {
        let sem = Arc::new(Semaphore::new(cfg.workers.max(1)));
        let mut join_set = JoinSet::new();

        for it in to_fetch {
            if shutdown.load(Ordering::Relaxed) {
                break;
            }
            let permit = sem.clone().acquire_owned().await?;
            let client = client.clone();
            let limiter = limiter.clone();
            let status = status.clone();
            let shutdown = shutdown.clone();
            let body_dir = body_dir.clone();
            let oc = cfg.oc.clone();
            let base_url = cfg.base_url.clone();
            let fetched = fetched.clone();
            let unavail_now = unavail_now.clone();
            let failed_vec = failed_vec.clone();
            let unavail_file = unavail_file.clone();
            let total_items = items.len();
            let base_cached = cached_count + reused_count;
            let route = item_route(cfg, spec, &it);
            let item_eff = it.eff.clone();
            let dup_status_fields = dup_status_fields.clone();
            let prior_failures = prior_failures.clone();

            join_set.spawn(async move {
                let _permit = permit;
                if shutdown.load(Ordering::Relaxed) {
                    return;
                }
                let url = match build_body_url(&base_url, spec, &oc, &it) {
                    Ok(u) => u,
                    Err(e) => {
                        let mut f = failed_vec.lock().await;
                        f.push(FailRecord {
                            serial: it.serial,
                            name: it.name,
                            error: redact_oc(&e.to_string()),
                        });
                        return;
                    }
                };
                let exp_serial = resolve_body_param_value(spec, &it);
                let repair_ctx = BodyRepair {
                    spec,
                    item: &it,
                    expected_serial: exp_serial,
                };
                match fetch_xml_url(
                    &client,
                    &limiter,
                    &url,
                    &shutdown,
                    body_request_timeout(spec),
                    Some(&repair_ctx),
                )
                .await
                {
                    Ok(mut data) => {
                        let mut verdict = validate_body_xml(&data, spec, &it, exp_serial, true);
                        if !matches!(verdict, XmlVerdict::Valid | XmlVerdict::Unavailable(_)) {
                            // 본문 텍스트의 bare `&`(baiPvcs)는 이스케이프 재파싱 + 신원·날짜·종류
                            // 전건 대조 통과가 확인될 때만 수리본을 본문 파일에 쓴다 (#119).
                            if let Some(fixed) =
                                repair_bai_pvcs_body(&data, spec, &it, exp_serial)
                            {
                                data = fixed;
                                verdict = validate_body_xml(&data, spec, &it, exp_serial, true);
                            }
                        }
                        // serial 드리프트인데 과거 반복 증거가 없으면 같은 실행에서 한 번 더
                        // 받아 확인한다 (#14). 재요청이 정상 본문이면 그 본문을 쓰고, 같은
                        // got serial 이 재현되면 unavailable 로 분류하며, 그 밖의 결과는
                        // 원래 실패를 그대로 남긴다.
                        let mut in_run_drift_reason: Option<String> = None;
                        if let XmlVerdict::ApiError(msg) = &verdict {
                            let msg = redact_oc(msg);
                            if serial_drift_got(&msg).is_some()
                                && DETERMINISTIC_UNAVAILABLE_MATRIX.iter().any(|(target, cat)| {
                                    *target == spec.dir_name && *cat == "serial_drift"
                                })
                                && deterministic_unavailable_reason(
                                    spec,
                                    &it.serial,
                                    &msg,
                                    &prior_failures,
                                )
                                .is_none()
                            {
                                if let Ok(data2) = fetch_xml_url(
                                    &client,
                                    &limiter,
                                    &url,
                                    &shutdown,
                                    body_request_timeout(spec),
                                    Some(&repair_ctx),
                                )
                                .await
                                {
                                    match validate_body_xml(&data2, spec, &it, exp_serial, true) {
                                        XmlVerdict::Valid => {
                                            data = data2;
                                            verdict = XmlVerdict::Valid;
                                        }
                                        XmlVerdict::ApiError(msg2) => {
                                            in_run_drift_reason = in_run_serial_drift_reason(
                                                spec,
                                                &it.serial,
                                                &msg,
                                                &redact_oc(&msg2),
                                            );
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        match verdict {
                            XmlVerdict::Valid => {}
                            XmlVerdict::Unavailable(reason) => {
                                let rec = UnavailRecord {
                                    serial: it.serial.clone(),
                                    name: it.name.clone(),
                                    reason,
                                    category: String::new(),
                                    eff: item_eff.clone(),
                                    route,
                                };
                                record_unavailable(&unavail_file, &unavail_now, &failed_vec, rec)
                                    .await;
                                return;
                            }
                            XmlVerdict::ApiError(msg)
                            | XmlVerdict::HtmlError(msg)
                            | XmlVerdict::Invalid(msg) => {
                                let msg = redact_oc(&msg);
                                // 반복 증거가 있는 결정적 상류 결함은 failed 대신 unavailable 로
                                // 기록해 완료를 막지 않는다 (#119).
                                if let Some((category, reason)) = deterministic_unavailable_reason(
                                    spec,
                                    &it.serial,
                                    &msg,
                                    &prior_failures,
                                ) {
                                    let rec = UnavailRecord {
                                        serial: it.serial.clone(),
                                        name: it.name.clone(),
                                        reason,
                                        category: category.to_string(),
                                        eff: item_eff.clone(),
                                        route,
                                    };
                                    record_unavailable(
                                        &unavail_file,
                                        &unavail_now,
                                        &failed_vec,
                                        rec,
                                    )
                                    .await;
                                    return;
                                }
                                if let Some(reason) = in_run_drift_reason.take() {
                                    let rec = UnavailRecord {
                                        serial: it.serial.clone(),
                                        name: it.name.clone(),
                                        reason,
                                        category: "serial_drift".to_string(),
                                        eff: item_eff.clone(),
                                        route,
                                    };
                                    record_unavailable(
                                        &unavail_file,
                                        &unavail_now,
                                        &failed_vec,
                                        rec,
                                    )
                                    .await;
                                    return;
                                }
                                println!(
                                    "[body] FAIL {} {} ({}): {}",
                                    spec.dir_name, it.serial, it.name, msg
                                );
                                let mut f = failed_vec.lock().await;
                                f.push(FailRecord {
                                    serial: it.serial,
                                    name: it.name,
                                    error: msg,
                                });
                                return;
                            }
                        }
                        let dst = match safe_body_path(&body_dir, &it.serial) {
                            Ok(p) => p,
                            Err(e) => {
                                let mut f = failed_vec.lock().await;
                                f.push(FailRecord {
                                    serial: it.serial,
                                    name: it.name,
                                    error: e.to_string(),
                                });
                                return;
                            }
                        };
                        if let Err(e) = atomic_write(&dst, &data) {
                            let mut f = failed_vec.lock().await;
                            f.push(FailRecord {
                                serial: it.serial,
                                name: it.name,
                                error: e.to_string(),
                            });
                            return;
                        }
                        let fnow = fetched.fetch_add(1, Ordering::Relaxed) + 1;
                        let unow = unavail_now.load(Ordering::Relaxed);
                        let fail_cnt = failed_vec.lock().await.len();
                        let done_now = fnow + unow + fail_cnt;
                        if should_report_progress(done_now, total_to_fetch) {
                            let dt = t0.elapsed().as_secs_f64().max(0.1);
                            let rate = done_now as f64 / dt;
                            let rem = (total_to_fetch.saturating_sub(done_now)) as f64 / rate.max(0.1);
                            println!(
                                "[body] {}: {}/{} (fetched={}, reused={}, unavail={}, failed={}, {:.2} req/s, eta={:.1}m)",
                                spec.dir_name,
                                base_cached + fnow,
                                total_items,
                                fnow,
                                reused_count,
                                unow,
                                fail_cnt,
                                rate,
                                rem / 60.0
                            );
                            let mut prog_payload = serde_json::json!({
                                "phase": "body",
                                "total": total_items,
                                "cached": base_cached + fnow,
                                "reused_prev": reused_count,
                                "fetched_now": fnow,
                                "skipped_source": skipped_source,
                                "unavailable": skipped_unavail + unow,
                                "failed": fail_cnt,
                                "rps": (rate * 100.0).round() / 100.0,
                                "eta_min": ((rem / 60.0) * 10.0).round() / 10.0,
                            });
                            if let Some(obj) = prog_payload.as_object_mut() {
                                obj.extend((*dup_status_fields).clone());
                            }
                            status
                                .update(spec.dir_name, prog_payload)
                                .await
                                .unwrap_or_else(|e| {
                                    eprintln!("[status] update failed: {e}");
                                });
                        }
                    }
                    Err(FetchError::Unavailable(reason)) => {
                        let rec = UnavailRecord {
                            serial: it.serial.clone(),
                            name: it.name.clone(),
                            reason,
                            category: String::new(),
                            eff: item_eff.clone(),
                            route,
                        };
                        record_unavailable(&unavail_file, &unavail_now, &failed_vec, rec).await;
                    }
                    Err(FetchError::Fatal(err)) => {
                        if shutdown.load(Ordering::Relaxed) && err == "shutdown requested" {
                            return;
                        }
                        // 반복 증거가 있는 결정적 상류 결함(HTTP 500/404·HTML·ill-formed 등)은
                        // failed 대신 unavailable 로 기록해 완료를 막지 않는다 (#119).
                        if let Some((category, reason)) = deterministic_unavailable_reason(
                            spec,
                            &it.serial,
                            &err,
                            &prior_failures,
                        ) {
                            let rec = UnavailRecord {
                                serial: it.serial.clone(),
                                name: it.name.clone(),
                                reason,
                                category: category.to_string(),
                                eff: item_eff.clone(),
                                route,
                            };
                            record_unavailable(&unavail_file, &unavail_now, &failed_vec, rec).await;
                            return;
                        }
                        println!(
                            "[body] FAIL {} {} ({}): {}",
                            spec.dir_name, it.serial, it.name, err
                        );
                        let mut f = failed_vec.lock().await;
                        f.push(FailRecord {
                            serial: it.serial,
                            name: it.name,
                            error: err,
                        });
                    }
                }
            });
        }

        while join_set.join_next().await.is_some() {}
    }

    let (nts_fetched_final, nts_unavail_final, nts_aborted) = if !nts_to_fetch.is_empty()
        && !shutdown.load(Ordering::Relaxed)
    {
        run_nts_batch(
            cfg,
            spec,
            &nts_to_fetch,
            &body_dir,
            &unavail_file,
            &failed_vec,
            &prior_failures,
            shutdown,
        )
        .await?
    } else {
        (0usize, 0usize, false)
    };

    let fetched_final = fetched.load(Ordering::Relaxed) + nts_fetched_final;
    let unavail_final = unavail_now.load(Ordering::Relaxed) + nts_unavail_final;
    drop(unavail_file);
    // 카탈로그와 본문·unavailable 기록을 같은 집합으로 맞춘다 (#915):
    // 빠진 법령의 옛 본문을 지우고, 본문을 확보한 법령의 unavailable 기록을 정리한다.
    let pruned_bodies = match prune_stale_bodies(&body_dir, &items) {
        Ok(n) => n,
        Err(e) => {
            failed_vec.lock().await.push(FailRecord {
                serial: String::new(),
                name: String::new(),
                error: format!("카탈로그에서 빠진 본문 정리 실패: {e}"),
            });
            0
        }
    };
    if pruned_bodies > 0 {
        println!("[body] target={} 카탈로그에서 빠진 옛 본문 {}개 제거", spec.dir_name, pruned_bodies);
    }
    match finalize_unavailable(&unavail_path, &items, &body_dir, |it| item_route(cfg, spec, it)) {
        Ok(n) => {
            if n > 0 {
                println!("[body] target={} unavailable 기록 {}건만 남김", spec.dir_name, n);
            }
        }
        Err(e) => {
            failed_vec.lock().await.push(FailRecord {
                serial: String::new(),
                name: String::new(),
                error: format!("unavailable 기록 정리 실패: {e}"),
            });
        }
    }
    // 최종 unavailable 목록 전건(기존 기록으로 건너뛴 건 포함, serial 정렬) (#119).
    // status 의 unavailable 카운트와 unavailable_items 길이가 항상 같도록 여기서 복원한다.
    let unavailable_items = match load_unavailable_status_items(&unavail_path) {
        Ok(items) => items,
        Err(e) => {
            failed_vec.lock().await.push(FailRecord {
                serial: String::new(),
                name: String::new(),
                error: format!("unavailable 기록 읽기 실패: {e}"),
            });
            Vec::new()
        }
    };
    let total_unavail = skipped_unavail + unavail_final;
    if unavailable_items.len() != total_unavail {
        failed_vec.lock().await.push(FailRecord {
            serial: String::new(),
            name: String::new(),
            error: format!(
                "unavailable 기록 수 불일치: status unavailable={} records={}",
                total_unavail,
                unavailable_items.len()
            ),
        });
    }
    let failed_final = failed_vec.lock().await;
    let failed_count = failed_final.len();

    let fail_path = out_dir.join("failed.jsonl");
    if failed_count > 0 {
        let mut buf: Vec<u8> = Vec::new();
        for r in failed_final.iter() {
            serde_json::to_writer(&mut buf, r)?;
            buf.push(b'\n');
        }
        atomic_write(&fail_path, &buf)?;
    } else if !shutdown.load(Ordering::Relaxed) && !nts_aborted {
        let _ = std::fs::remove_file(&fail_path);
    }

    let written = write_manifest(&out_dir, &body_dir, cfg, spec, &items)?;
    let dt = t0.elapsed().as_secs_f64();
    let interrupted = shutdown.load(Ordering::Relaxed);
    // `--nts-limit` 로 잘린 몫은 성공으로 세지 않는다 (#767).
    let accounted = written + skipped_source + total_unavail;
    let is_incomplete = interrupted
        || failed_count > 0
        || nts_aborted
        || nts_truncated_count > 0
        || accounted != items.len();

    let phase = if interrupted {
        "interrupted"
    } else if nts_aborted {
        "partial_nts_circuit_breaker"
    } else if is_incomplete {
        "incomplete"
    } else {
        "done"
    };
    let incomplete_msg = is_incomplete.then(|| {
        format!(
            "target {} incomplete: manifest={}/{} (skipped_source={}, unavailable={}, failed={}, nts_aborted={}, nts_truncated={}, interrupted={})",
            spec.dir_name,
            written,
            items.len(),
            skipped_source,
            total_unavail,
            failed_count,
            nts_aborted,
            nts_truncated_count,
            interrupted
        )
    });
    let mut status_payload = serde_json::json!({
        "phase": phase,
        "total": items.len(),
        "cached": written,
        "reused_prev": reused_count,
        "nts_reused_staging": nts_reused_staging,
        "fetched_now": fetched_final,
        "nts_fetched": nts_fetched_final,
        "nts_aborted": nts_aborted,
        "skipped_source": skipped_source,
        "unavailable": unavailable_items.len(),
        "unavailable_items": unavailable_items,
        "failed": failed_count,
        "nts_truncated": nts_truncated_count,
        "interrupted": interrupted,
        "elapsed_sec": (dt * 10.0).round() / 10.0,
    });
    if let Some(obj) = status_payload.as_object_mut() {
        obj.extend((*dup_status_fields).clone());
    }
    if let (Some(msg), Some(obj)) = (&incomplete_msg, status_payload.as_object_mut()) {
        obj.insert("error".to_string(), serde_json::Value::String(msg.clone()));
    }
    status.update(spec.dir_name, status_payload).await?;
    println!(
        "[done] target={} manifest={}/{} reused={} nts_staging={} fetched_now={} nts_fetched={} unavail={} failed={} nts_aborted={} elapsed={:.1}s",
        spec.dir_name,
        written,
        items.len(),
        reused_count,
        nts_reused_staging,
        fetched_final,
        nts_fetched_final,
        unavail_final,
        failed_count,
        nts_aborted,
        dt
    );
    if let Some(msg) = incomplete_msg {
        let pure_interrupt =
            interrupted && failed_count == 0 && !nts_aborted && nts_truncated_count == 0;
        return Err(anyhow::Error::new(TargetRunError {
            message: msg,
            pure_interrupt,
            status_recorded: true,
        }));
    }
    Ok(())
}

async fn run_nts_batch(
    cfg: &FetchConfig,
    spec: &'static TargetSpec,
    items: &[CatalogItem],
    body_dir: &Path,
    unavail_file: &Arc<Mutex<std::fs::File>>,
    failed_vec: &Arc<Mutex<Vec<FailRecord>>>,
    prior_failures: &Arc<HashMap<String, Vec<String>>>,
    shutdown: &Arc<AtomicBool>,
) -> Result<(usize, usize, bool)> {
    let nts_client = Arc::new(make_nts_client()?);
    let nts_limiter = Arc::new(RateLimiter::new(cfg.nts_rps.clamp(0.5, 5.0)));
    let sem = Arc::new(Semaphore::new(cfg.nts_workers.max(1)));
    let stop = Arc::new(AtomicBool::new(false));
    let nts_fetched = Arc::new(AtomicUsize::new(0));
    let nts_unavail = Arc::new(AtomicUsize::new(0));
    let done_cnt = Arc::new(AtomicUsize::new(0));
    let consec_fails = Arc::new(AtomicUsize::new(0));
    let total = items.len();
    let t0 = Instant::now();
    let endpoints = Arc::new(cfg.nts_endpoints.clone());
    let max_consec = cfg.nts_max_consecutive_fails;

    println!(
        "[nts] target={} todo={} nts_rps={} nts_workers={} max_consecutive_fails={}",
        spec.dir_name, total, cfg.nts_rps, cfg.nts_workers, max_consec
    );

    let mut join_set = JoinSet::new();
    for it in items.iter().cloned() {
        if shutdown.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
            break;
        }
        let permit = sem.clone().acquire_owned().await?;
        let nts_client = nts_client.clone();
        let nts_limiter = nts_limiter.clone();
        let endpoints = endpoints.clone();
        let shutdown = shutdown.clone();
        let stop = stop.clone();
        let body_dir = body_dir.to_path_buf();
        let unavail_file = unavail_file.clone();
        let failed_vec = failed_vec.clone();
        let nts_fetched = nts_fetched.clone();
        let nts_unavail = nts_unavail.clone();
        let done_cnt = done_cnt.clone();
        let consec_fails = consec_fails.clone();
        let prior_failures = prior_failures.clone();

        join_set.spawn(async move {
            let _permit = permit;
            let backoffs = [0u64, RETRY_BACKOFF_SECS[0], RETRY_BACKOFF_SECS[1]];
            let mut last_err;
            let mut outcome: Option<std::result::Result<(String, String), String>> = None;

            for (attempt, &secs) in backoffs.iter().enumerate() {
                if shutdown.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
                    return;
                }
                if secs > 0 {
                    tokio::time::sleep(Duration::from_secs(secs)).await;
                }
                if shutdown.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
                    return;
                }
                match spec.nts_mode {
                    NtsMode::PrecFallback => {
                        let evt = if it.evt_kind.is_some() || it.evt_kind_code.is_some() {
                            Some(EvtInfo {
                                kind_name: it.evt_kind.clone().unwrap_or_default(),
                                kind_code: it.evt_kind_code.clone().unwrap_or_default(),
                            })
                        } else {
                            None
                        };
                        match scrape_prec_one(&nts_client, &endpoints, &it.serial, evt.as_ref(), &nts_limiter).await {
                            Ok(rec) => match rec.status.as_str() {
                                STATUS_OK if !rec.xml.is_empty() => {
                                    outcome = Some(Ok((STATUS_OK.to_string(), rec.xml)));
                                    break;
                                }
                                STATUS_EMPTY | STATUS_OK => {
                                    outcome = Some(Ok((STATUS_EMPTY.to_string(), "empty NTS content".to_string())));
                                    break;
                                }
                                STATUS_NO_DCM_ID => {
                                    outcome = Some(Ok((STATUS_NO_DCM_ID.to_string(), "missing ntstDcmId".to_string())));
                                    break;
                                }
                                _ => last_err = format!("{}: {}", rec.status, rec.msg),
                            },
                            Err(e) => last_err = e.to_string(),
                        }
                    }
                    NtsMode::CgmExpcBody {
                        default_org_code,
                        default_org_name,
                    } => {
                        let dcm_id = it.detail_link.as_deref().and_then(extract_dcm_id);
                        let Some(dcm_id) = dcm_id else {
                            outcome = Some(Ok((STATUS_NO_DCM_ID.to_string(), "missing ntstDcmId in detail_link".to_string())));
                            break;
                        };
                        let meta = CgmMeta {
                            org_code: it
                                .org_code
                                .clone()
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| default_org_code.to_string()),
                            org_name: it
                                .org_name
                                .clone()
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| default_org_name.to_string()),
                            inq_code: String::new(),
                            inq_name: String::new(),
                            name: it.name.clone(),
                            kind: it.kind.clone(),
                            eff: it.eff.clone(),
                            data_date: String::new(),
                        };
                        match scrape_cgm_expc_one(&nts_client, &endpoints, &it.serial, &dcm_id, &meta, &nts_limiter).await {
                            Ok(rec) => match rec.status.as_str() {
                                STATUS_OK if !rec.xml.is_empty() => {
                                    outcome = Some(Ok((STATUS_OK.to_string(), rec.xml)));
                                    break;
                                }
                                STATUS_EMPTY | STATUS_OK => {
                                    outcome = Some(Ok((STATUS_EMPTY.to_string(), "empty NTS content".to_string())));
                                    break;
                                }
                                _ => last_err = format!("{}: {}", rec.status, rec.msg),
                            },
                            Err(e) => last_err = e.to_string(),
                        }
                    }
                    NtsMode::None => return,
                }
                if attempt + 1 >= backoffs.len() {
                    outcome = Some(Err(last_err.clone()));
                }
            }

            let d = done_cnt.fetch_add(1, Ordering::Relaxed) + 1;
            match outcome {
                Some(Ok((st, payload))) if st == STATUS_OK => {
                    match safe_body_path(&body_dir, &it.serial)
                        .and_then(|dst| atomic_write(&dst, payload.as_bytes()))
                    {
                        Err(e) => {
                            let mut f = failed_vec.lock().await;
                            f.push(FailRecord {
                                serial: it.serial,
                                name: it.name,
                                error: e.to_string(),
                            });
                        }
                        Ok(()) => {
                            nts_fetched.fetch_add(1, Ordering::Relaxed);
                            consec_fails.store(0, Ordering::Relaxed);
                        }
                    }
                }
                Some(Ok((_, reason))) => {
                    consec_fails.store(0, Ordering::Relaxed);
                    let rec = UnavailRecord {
                        serial: it.serial.clone(),
                        name: it.name.clone(),
                        reason,
                        category: String::new(),
                        eff: it.eff.clone(),
                        route: ROUTE_NTS,
                    };
                    let mut uf = unavail_file.lock().await;
                    match write_unavail_record(&mut uf, &rec) {
                        Ok(()) => {
                            drop(uf);
                            nts_unavail.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            drop(uf);
                            failed_vec.lock().await.push(FailRecord {
                                serial: it.serial.clone(),
                                name: it.name.clone(),
                                error: format!("unavailable 기록 실패: {e}"),
                            });
                        }
                    }
                }
                Some(Err(err))
                    if deterministic_unavailable_reason(spec, &it.serial, &err, &prior_failures)
                        .is_some() =>
                {
                    // 반복 증거가 있는 결정적 결함(NTS 신원 불일치 등)은 failed 대신
                    // unavailable 로 명시 기록해 완료를 막지 않는다 (#14). 본문은
                    // 신원이 달라 저장하지 않는다.
                    let (category, reason) =
                        deterministic_unavailable_reason(spec, &it.serial, &err, &prior_failures)
                            .unwrap();
                    // 결정적 분류는 성공이 아니므로 연속 실패 스트릭을 리셋하지 않는다.
                    // 상류 세션 회귀로 전건 신원 불일치가 나면 회로 차단이 늦어지기
                    // 때문이다. 그렇다고 실패로 세지도 않는다(명시 unavailable 이다).
                    let rec = UnavailRecord {
                        serial: it.serial.clone(),
                        name: it.name.clone(),
                        reason,
                        category: category.to_string(),
                        eff: it.eff.clone(),
                        route: ROUTE_NTS,
                    };
                    let mut uf = unavail_file.lock().await;
                    match write_unavail_record(&mut uf, &rec) {
                        Ok(()) => {
                            drop(uf);
                            nts_unavail.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            drop(uf);
                            failed_vec.lock().await.push(FailRecord {
                                serial: it.serial.clone(),
                                name: it.name.clone(),
                                error: format!("unavailable 기록 실패: {e}"),
                            });
                        }
                    }
                }
                Some(Err(err)) => {
                    let cf = consec_fails.fetch_add(1, Ordering::Relaxed) + 1;
                    {
                        let mut f = failed_vec.lock().await;
                        f.push(FailRecord {
                            serial: it.serial,
                            name: it.name,
                            error: err.chars().take(200).collect(),
                        });
                    }
                    if max_consec > 0 && cf >= max_consec && !stop.swap(true, Ordering::Relaxed) {
                        println!(
                            "[nts] CIRCUIT BREAKER: target={} consecutive_fails={}; stopping NTS requests cleanly",
                            spec.dir_name, cf
                        );
                    }
                }
                None => {}
            }

            if d % 100 == 0 || d == total {
                let rate = d as f64 / t0.elapsed().as_secs_f64().max(0.1);
                println!(
                    "[nts] {}: {}/{} (ok={}, unavail={}, {:.2} req/s)",
                    spec.dir_name,
                    d,
                    total,
                    nts_fetched.load(Ordering::Relaxed),
                    nts_unavail.load(Ordering::Relaxed),
                    rate
                );
            }
        });
    }
    while join_set.join_next().await.is_some() {}
    Ok((
        nts_fetched.load(Ordering::Relaxed),
        nts_unavail.load(Ordering::Relaxed),
        stop.load(Ordering::Relaxed),
    ))
}

/// 본문 수집 진행 보고 시점: 200건 주기마다, 그리고 마지막 건에서 보고한다
/// (ingest#104 validNB1: 주기 갈래가 시험에 고정되지 않아 변이가 생존했다).
/// `done_now`는 성공 건수 증가 뒤에만 계산되므로 0인 호출은 도달할 수 없지만,
/// 0 % 200 == 0으로 첫 보고가 나가는 일을 막기 위해 명시적으로 제외한다.
fn should_report_progress(done_now: usize, total_to_fetch: usize) -> bool {
    done_now > 0 && (done_now % 200 == 0 || done_now == total_to_fetch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::targets::find_target;


    #[test]
    fn progress_report_fires_every_200_and_at_completion_104() {
        // ingest#104 validNB1 (INV-10): 200건 주기 갈래와 완료 갈래를 양성/음성으로 고정한다.
        assert!(should_report_progress(200, 1000));
        assert!(should_report_progress(400, 1000));
        assert!(should_report_progress(1000, 1000));
        assert!(should_report_progress(37, 37), "주기가 아니어도 마지막 건은 보고");
        assert!(should_report_progress(200, 200));
        assert!(!should_report_progress(1, 1000));
        assert!(!should_report_progress(199, 1000));
        assert!(!should_report_progress(201, 1000));
        assert!(!should_report_progress(399, 1000));
        assert!(!should_report_progress(0, 1000), "0건에서는 보고하지 않는다");
        assert!(!should_report_progress(0, 0));
    }

    #[test]
    fn retry_after_accepts_delay_seconds_and_http_dates() {
        let now = chrono::DateTime::parse_from_rfc2822("Sun, 06 Nov 1994 08:49:37 GMT")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(parse_retry_after("120", now), Some(120.0));
        assert_eq!(parse_retry_after("-5", now), None);
        // IMF-fixdate / RFC 850 / asctime 모두 같은 시각(+90초)으로 읽힌다.
        for raw in [
            "Sun, 06 Nov 1994 08:51:07 GMT",
            "Sunday, 06-Nov-94 08:51:07 GMT",
            "Sun Nov  6 08:51:07 1994",
        ] {
            assert_eq!(parse_retry_after(raw, now), Some(90.0), "{raw}");
        }
        // 지난 날짜는 즉시 재시도(0초), 깨진 값은 없음으로 접는다.
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:00:00 GMT", now),
            Some(0.0)
        );
        assert_eq!(parse_retry_after("soon", now), None);
    }

    #[test]
    fn dateless_body_swap_is_caught_by_manifest_sha() {
        let spec = find_target("elaw").unwrap();
        assert!(!body_has_date_tag(spec));
        let dir = std::env::temp_dir().join(format!("klaw_814_manifest_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let body = dir.join("101.xml");
        std::fs::write(&body, b"<Law><body>v1</body></Law>").unwrap();
        let mut hasher = Sha256::new();
        hasher.update(b"<Law><body>v1</body></Law>");
        let sha = hex::encode(hasher.finalize());
        std::fs::write(
            dir.join("manifest.jsonl"),
            format!(
                "{{\"serial\":\"101\",\"eff\":\"20260101\",\"bytes\":25,\"sha256\":\"{sha}\"}}\n"
            ),
        )
        .unwrap();
        let item = CatalogItem {
            serial: "101".to_string(),
            body_id: None,
            law_id: String::new(),
            name: "test".to_string(),
            kind: String::new(),
            eff: "20260101".to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };
        let manifest = load_manifest_sha_map(&dir).unwrap();
        assert!(manifest_body_ok(&manifest, spec, &item, "101", &body));
        // eff 는 그대로인데 본문만 다른 판본으로 바뀌면 믿지 않는다.
        std::fs::write(&body, b"<Law><body>v2</body></Law>").unwrap();
        assert!(!manifest_body_ok(&manifest, spec, &item, "101", &body));
        // manifest 에 없는 serial 도 믿지 않고, manifest 자체가 없으면 기존 판정 유지.
        let mut other = item.clone();
        other.serial = "102".to_string();
        assert!(!manifest_body_ok(&manifest, spec, &other, "102", &body));
        assert!(manifest_body_ok(&None, spec, &item, "101", &body));
        // 깨진 manifest 는 침묵 통과하지 않는다.
        std::fs::write(
            dir.join("manifest.jsonl"),
            "{\"serial\":\"101\",\"sha256\":\"x\"}\n",
        )
        .unwrap();
        assert!(load_manifest_sha_map(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn law_cached_body_before_catalog_eff_reused_only_when_catalog_verified() {
        // #14: law 본문 시행일자가 카탈로그 eff(시행예정 포함)보다 과거여도,
        // 카탈로그로 eff 불변이 확인된 재사용은 허용하고 출처 미확인 캐시는
        // 정확 일치를 요구해 다시 받게 한다 (INV-10 양성/음성 쌍).
        let spec = find_target("law").unwrap();
        let dir = std::env::temp_dir().join(format!("klaw_14_law_eff_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let body = dir.join("253527.xml");
        std::fs::write(
            &body,
            r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보><법령일련번호>253527</법령일련번호><법령ID>001234</법령ID><법종구분>법률</법종구분><공포일자>20251231</공포일자><시행일자>20260101</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조 목적</조문내용></조문단위></조문></법령>"#,
        )
        .unwrap();
        let item = CatalogItem {
            serial: "253527".to_string(),
            body_id: None,
            law_id: "001234".to_string(),
            name: "시험법".to_string(),
            kind: "법률".to_string(),
            eff: "20260701".to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };
        assert!(
            is_valid_cached_body_xml(&body, spec, &item, "253527", true, true),
            "카탈로그 eff 불변 확인 시 재사용해야 함"
        );
        assert!(
            !is_valid_cached_body_xml(&body, spec, &item, "253527", true, false),
            "출처 미확인 캐시는 재사용하지 않아야 함"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builds_urls_with_trimmed_base_url() {
        let law = find_target("law").unwrap();
        let list_url = build_list_url("https://www.law.go.kr/DRF/", law, "TESTKEY", 2).unwrap();
        assert!(list_url.starts_with("https://www.law.go.kr/DRF/lawSearch.do?"));
        assert!(!list_url.contains("//lawSearch.do"));
        assert!(list_url.contains("target=law"));
        assert!(list_url.contains("page=2"));

        let item = CatalogItem {
            serial: "253527".to_string(),
            body_id: None,
            law_id: "010719".to_string(),
            name: "test".to_string(),
            kind: "법률".to_string(),
            eff: "20230808".to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };
        let eflaw = find_target("eflaw_current").unwrap();
        let body_url = build_body_url("https://example.test/DRF", eflaw, "TESTKEY", &item).unwrap();
        assert!(body_url.starts_with("https://example.test/DRF/lawService.do?"));
        assert!(body_url.contains("target=eflaw"));
        assert!(body_url.contains("MST=253527"));
        assert!(body_url.contains("efYd=20230808"));

        let composite_item = CatalogItem {
            serial: "253527_20270101".to_string(),
            body_id: Some("253527".to_string()),
            eff: "20270101".to_string(),
            ..item
        };
        let upcoming = find_target("eflaw_upcoming").unwrap();
        let upcoming_url =
            build_body_url("https://example.test/DRF", upcoming, "TESTKEY", &composite_item)
                .unwrap();
        assert!(upcoming_url.contains("MST=253527&"));
        assert!(!upcoming_url.contains("MST=253527_20270101"));
        assert!(upcoming_url.contains("efYd=20270101"));
    }

    async fn spawn_mock_nts_server(fail_all: bool) -> (String, tokio::task::JoinHandle<()>) {
        spawn_mock_nts_server_mode(fail_all, false).await
    }

    async fn spawn_mock_nts_server_mode(
        fail_all: bool,
        identity_mismatch: bool,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    // 본문(ntstDcmId)이 헤더와 다른 패킷으로 올 수 있어 Content-Length 만큼 읽는다.
                    let mut raw: Vec<u8> = Vec::new();
                    let mut chunk = vec![0u8; 4096];
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&raw);
                        if let Some(head_end) = text.find("\r\n\r\n") {
                            let want: usize = text[..head_end]
                                .lines()
                                .find_map(|line| {
                                    line.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .and_then(|v| v.trim().parse().ok())
                                })
                                .unwrap_or(0);
                            if raw.len() >= head_end + 4 + want {
                                break;
                            }
                        }
                    }
                    let req = String::from_utf8_lossy(&raw);
                    let first_line = req.lines().next().unwrap_or("");
                    let resp = if fail_all {
                        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    } else if first_line.starts_with("GET /precInfoP.do") {
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{addr}/qt/USEQTA002P.do?ntstDcmId=990001\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else if first_line.starts_with("POST /action.do") {
                        // 요청 본문의 ntstDcmId 를 응답 신원으로 되돌려준다 (#14 대조).
                        // URL 인코딩된 따옴표(%22)의 숫자를 건너뛰고 5자리 이상 숫자열만 본다.
                        let decoded = req.replace("%22", "\"");
                        let echo_id: String = decoded
                            .split("ntstDcmId")
                            .nth(1)
                            .map(|rest| {
                                let mut best = String::new();
                                let mut cur = String::new();
                                for c in rest.chars() {
                                    if c.is_ascii_digit() {
                                        cur.push(c);
                                    } else {
                                        if cur.len() >= 5 && best.is_empty() {
                                            best = cur.clone();
                                        }
                                        cur.clear();
                                    }
                                }
                                if cur.len() >= 5 && best.is_empty() {
                                    best = cur;
                                }
                                best
                            })
                            .unwrap_or_default();
                        let response_id = if identity_mismatch {
                            "990002".to_string()
                        } else {
                            echo_id
                        };
                        let body = serde_json::json!({
                            "status": "SUCCESS",
                            "data": {
                                "ASIQTB002PR01": {
                                    "dcmDVO": {
                                        "ntstDcmId": response_id,
                                        "ntstDcmTtl": "모의 국세 판례/해석 제목",
                                        "ntstDcmDscmCntn": "대법원-2025-두-1234",
                                        "ntstDcmRgtDt": "2025.05.10",
                                        "frsRgtDtm": "20250511",
                                        "ntstDcmClCd": "09",
                                        "ntstDcmDcsClCd": "10",
                                        "ntstDcmGistCntn": "모의 요지",
                                        "ntstDcmRplyCntn": "모의 회답"
                                    },
                                    "dcmHwpEditorDVOList": [
                                        {"dcmFleTy": "html", "dcmFleByte": "<p>모의 상세 본문</p>"}
                                    ],
                                    "dcmRltnStttList": [{"ntstTextNm": "소득세법 제1조"}]
                                }
                            }
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (base, handle)
    }

    #[tokio::test]
    async fn nts_prec_and_cgm_scrape_and_staging_reuse_work_end_to_end() {
        let (base, srv) = spawn_mock_nts_server(false).await;
        let tmp = std::env::temp_dir().join(format!("klaw_fetch_nts_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        let staging = tmp.join("staging");
        std::fs::create_dir_all(snap.join("prec/list")).unwrap();
        std::fs::create_dir_all(snap.join("ntsCgmExpc/list")).unwrap();
        std::fs::create_dir_all(staging.join("prec/body")).unwrap();

        // Pre-staged prec XML (should be hardlinked without HTTP call)
        let staged_xml = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>1001</판례정보일련번호><사건명><![CDATA[스테이징 테스트]]></사건명><판례내용><![CDATA[충분한 길이의 스테이징 본문 내용이 여기에 들어갑니다. 200바이트를 넘기기 위한 추가 텍스트입니다. 012345678901234567890123456789]]></판례내용></PrecService>"#;
        std::fs::write(staging.join("prec/body/1001.xml"), staged_xml).unwrap();

        // Cached prec list page with 2 NTS items (1001 staged, 1002 live mock)
        let prec_list = r#"<?xml version="1.0" encoding="UTF-8"?><PrecSearch><totalCnt>2</totalCnt><prec><판례일련번호>1001</판례일련번호><사건명>A</사건명><사건번호>1</사건번호><선고일자>20250101</선고일자><데이터출처명>국세법령정보시스템</데이터출처명><사건종류명>일반행정</사건종류명><사건종류코드>400107</사건종류코드></prec><prec><판례일련번호>1002</판례일련번호><사건명>B</사건명><사건번호>2</사건번호><선고일자>20250102</선고일자><데이터출처명>국세법령정보시스템</데이터출처명><사건종류명>일반행정</사건종류명><사건종류코드>400107</사건종류코드></prec></PrecSearch>"#;
        std::fs::write(snap.join("prec/list/page_00001.xml"), prec_list).unwrap();

        // Cached ntsCgmExpc list page
        let cgm_list = r#"<?xml version="1.0" encoding="UTF-8"?><CgmExpc><totalCnt>1</totalCnt><cgmExpc><법령해석일련번호>2001</법령해석일련번호><안건명>C</안건명><안건번호>질의-1</안건번호><해석일자>2025.05.10</해석일자><해석기관명>국세청</해석기관명><해석기관코드>1210000</해석기관코드><법령해석상세링크>https://taxlaw.nts.go.kr/qt/USEQTA002P.do?ntstDcmId=010000000000053861</법령해석상세링크></cgmExpc></CgmExpc>"#;
        std::fs::write(snap.join("ntsCgmExpc/list/page_00001.xml"), cgm_list).unwrap();

        let cfg = FetchConfig {
            oc: "DUMMY".into(),
            base_url: "http://127.0.0.1:1/unused".into(),
            snapshot: snap.clone(),
            reuse_from: None,
            rps: 10.0,
            workers: 2,
            limit: 0,
            list_only_override: false,
            include_nts: true,
            nts_rps: 5.0,
            nts_workers: 2,
            nts_max_consecutive_fails: 5,
            nts_limit: 0,
            nts_staging: Some(staging),
            nts_endpoints: NtsEndpointConfig {
                action_url: format!("{base}/action.do"),
                law_prec_url: format!("{base}/precInfoP.do"),
            },
        };

        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(10.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));

        run_target(&client, &limiter, &status, &cfg, find_target("prec").unwrap(), &shutdown).await.unwrap();
        run_target(&client, &limiter, &status, &cfg, find_target("ntsCgmExpc").unwrap(), &shutdown).await.unwrap();

        let prec_manifest = std::fs::read_to_string(snap.join("prec/manifest.jsonl")).unwrap();
        assert_eq!(prec_manifest.lines().count(), 2);
        let p1002 = std::fs::read_to_string(snap.join("prec/body/1002.xml")).unwrap();
        assert!(p1002.contains("<PrecService>"));
        assert!(p1002.contains("<사건종류명><![CDATA[일반행정]]></사건종류명>"));

        let cgm_manifest = std::fs::read_to_string(snap.join("ntsCgmExpc/manifest.jsonl")).unwrap();
        assert_eq!(cgm_manifest.lines().count(), 1);
        let c2001 = std::fs::read_to_string(snap.join("ntsCgmExpc/body/2001.xml")).unwrap();
        assert!(c2001.contains("<CgmExpcService>"));
        assert!(c2001.contains("<해석일자>20250510</해석일자>"));
        assert!(c2001.contains("<회답><![CDATA[모의 회답]]></회답>"));

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    async fn spawn_mock_drf_server() -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/DRF");
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path_q = first_line.split_whitespace().nth(1).unwrap_or("");
                    let parsed = Url::parse(&format!("http://localhost{path_q}")).unwrap();
                    let qp: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
                    let target = qp.get("target").map(String::as_str).unwrap_or("");
                    let mst = qp.get("MST").map(String::as_str).unwrap_or("");
                    let efyd = qp.get("efYd").map(String::as_str).unwrap_or("");

                    let xml_body = if parsed.path() == "/DRF/lawSearch.do" && target == "law" {
                        Some(r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>2</totalCnt><law><법령일련번호>101</법령일련번호><법령ID>000101</법령ID><법령명한글>캐시복구법</법령명한글><법령구분명>법률</법령구분명><시행일자>20260101</시행일자></law><law><법령일련번호>102</법령일련번호><법령ID>000102</법령ID><법령명한글>재사용검증법</법령명한글><법령구분명>법률</법령구분명><시행일자>20260101</시행일자></law></LawSearch>"#.to_string())
                    } else if parsed.path() == "/DRF/lawService.do" && target == "law" && (mst == "101" || mst == "102") {
                        Some(format!(
                            r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보><법령ID>000{mst}</법령ID><법령명_한글>복구법{mst}</법령명_한글><법종구분>법률</법종구분><시행일자>20260101</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조(목적) 정상 본문 {mst}이다.</조문내용></조문단위></조문></법령>"#
                        ))
                    } else if parsed.path() == "/DRF/lawSearch.do" && target == "eflaw" {
                        Some(r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>2</totalCnt><law><법령일련번호>555</법령일련번호><법령ID>001234</법령ID><법령명한글>단계시행법</법령명한글><법령구분명>법률</법령구분명><시행일자>20260701</시행일자></law><law><법령일련번호>555</법령일련번호><법령ID>001234</법령ID><법령명한글>단계시행법</법령명한글><법령구분명>법률</법령구분명><시행일자>20270101</시행일자></law></LawSearch>"#.to_string())
                    } else if parsed.path() == "/DRF/lawService.do" && target == "eflaw" && mst == "555" && (efyd == "20260701" || efyd == "20270101") {
                        Some(format!(
                            r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보><법령ID>001234</법령ID><법령명_한글>단계시행법</법령명_한글><법종구분>법률</법종구분><시행일자>{efyd}</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조(목적) {efyd} 시행 본문이다.</조문내용></조문단위></조문></법령>"#
                        ))
                    } else {
                        None
                    };

                    let resp = if let Some(body) = xml_body {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (base, handle)
    }

    #[tokio::test]
    async fn refetches_corrupt_body_cache_removes_stale_failed_and_preserves_multi_efyd() {
        let (base, srv) = spawn_mock_drf_server().await;
        let tmp = std::env::temp_dir().join(format!("klaw_fetch_525_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let prev = tmp.join("prev");
        let snap = tmp.join("snap");

        // 1. Corrupt >40-byte HTML in both current body cache (101.xml) and reuse_from snapshot (102.xml),
        //    plus a stale failed.jsonl from a prior run (#525).
        std::fs::create_dir_all(snap.join("law/body")).unwrap();
        std::fs::write(
            snap.join("law/body/101.xml"),
            "<html><body>502 Bad Gateway from upstream proxy server</body></html>",
        )
        .unwrap();
        std::fs::write(
            snap.join("law/failed.jsonl"),
            "{\"serial\":\"101\",\"name\":\"캐시복구법\",\"error\":\"HTTP 502\"}\n",
        )
        .unwrap();

        std::fs::create_dir_all(prev.join("law/body")).unwrap();
        std::fs::write(
            prev.join("law/catalog.jsonl"),
            "{\"serial\":\"102\",\"law_id\":\"000102\",\"name\":\"재사용검증법\",\"kind\":\"법률\",\"eff\":\"20260101\"}\n",
        )
        .unwrap();
        std::fs::write(
            prev.join("law/body/102.xml"),
            "<html><body>504 Gateway Timeout from upstream server</body></html>",
        )
        .unwrap();

        // 2. Legacy single-MST eflaw_upcoming snapshot for 20260701 (should be reused for 555_20260701,
        //    while 555_20270101 is fetched live with MST=555&efYd=20270101).
        std::fs::create_dir_all(prev.join("eflaw_upcoming/body")).unwrap();
        std::fs::write(
            prev.join("eflaw_upcoming/catalog.jsonl"),
            "{\"serial\":\"555\",\"law_id\":\"001234\",\"name\":\"단계시행법\",\"kind\":\"법률\",\"eff\":\"20260701\"}\n",
        )
        .unwrap();
        let prev_555_xml = r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보><법령ID>001234</법령ID><법령명_한글>단계시행법</법령명_한글><법종구분>법률</법종구분><시행일자>20260701</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조(목적) 이전 스냅샷 20260701 시행 본문이다.</조문내용></조문단위></조문></법령>"#;
        std::fs::write(prev.join("eflaw_upcoming/body/555.xml"), prev_555_xml).unwrap();

        let cfg = FetchConfig {
            oc: "DUMMY".into(),
            base_url: base,
            snapshot: snap.clone(),
            reuse_from: Some(prev.clone()),
            rps: 20.0,
            workers: 2,
            limit: 0,
            list_only_override: false,
            include_nts: false,
            nts_rps: 1.0,
            nts_workers: 1,
            nts_max_consecutive_fails: 5,
            nts_limit: 0,
            nts_staging: None,
            nts_endpoints: NtsEndpointConfig {
                action_url: "http://127.0.0.1:1/unused".into(),
                law_prec_url: "http://127.0.0.1:1/unused".into(),
            },
        };

        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(20.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));

        run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("law").unwrap(),
            &shutdown,
        )
        .await
        .unwrap();

        assert!(
            !snap.join("law/failed.jsonl").exists(),
            "stale failed.jsonl must be removed after 0-failure completion"
        );
        let b101 = std::fs::read_to_string(snap.join("law/body/101.xml")).unwrap();
        let b102 = std::fs::read_to_string(snap.join("law/body/102.xml")).unwrap();
        assert!(b101.contains("정상 본문 101이다."));
        assert!(b102.contains("정상 본문 102이다."));
        let law_manifest = std::fs::read_to_string(snap.join("law/manifest.jsonl")).unwrap();
        assert_eq!(law_manifest.lines().count(), 2);

        run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("eflaw_upcoming").unwrap(),
            &shutdown,
        )
        .await
        .unwrap();

        let ef_cat = std::fs::read_to_string(snap.join("eflaw_upcoming/catalog.jsonl")).unwrap();
        assert_eq!(ef_cat.lines().count(), 2);
        let ef_man = std::fs::read_to_string(snap.join("eflaw_upcoming/manifest.jsonl")).unwrap();
        assert_eq!(ef_man.lines().count(), 2);

        let p_a = snap.join("eflaw_upcoming/body/555_20260701.xml");
        let p_b = snap.join("eflaw_upcoming/body/555_20270101.xml");
        let xml_a = std::fs::read_to_string(&p_a).unwrap();
        let xml_b = std::fs::read_to_string(&p_b).unwrap();
        assert!(xml_a.contains("이전 스냅샷 20260701 시행 본문이다."));
        assert!(xml_b.contains("20270101 시행 본문이다."));

        let parsed_a = klaw_xml::kdocs::parse_doc_xml(p_a.to_str().unwrap(), "eflaw_upcoming")
            .unwrap()
            .unwrap();
        let parsed_b = klaw_xml::kdocs::parse_doc_xml(p_b.to_str().unwrap(), "eflaw_upcoming")
            .unwrap()
            .unwrap();
        assert_eq!(parsed_a.id, "EFLAW_UPCOMING_001234_555_20260701");
        assert_eq!(parsed_b.id, "EFLAW_UPCOMING_001234_555_20270101");

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    async fn spawn_list_server(pages: Vec<String>) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/DRF");
        let pages = Arc::new(pages);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let pages = pages.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path_q = req
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("");
                    let parsed = Url::parse(&format!("http://localhost{path_q}")).unwrap();
                    let qp: HashMap<String, String> =
                        parsed.query_pairs().into_owned().collect();
                    let page: usize = qp
                        .get("page")
                        .and_then(|p| p.parse().ok())
                        .unwrap_or(1);
                    let body = pages.get(page.saturating_sub(1)).cloned().unwrap_or_else(|| {
                        "<LawSearch><totalCnt>0</totalCnt></LawSearch>".to_string()
                    });
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (base, handle)
    }

    fn law_item(serial: usize) -> String {
        format!(
            "<law><법령일련번호>{serial}</법령일련번호><법령ID>9{serial:05}</법령ID><법령명한글>법{serial}</법령명한글><법령구분명>법률</법령구분명><시행일자>20260101</시행일자></law>"
        )
    }

    fn law_page(total: usize, serials: &[usize]) -> String {
        let mut body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><LawSearch><target>law</target><totalCnt>{total}</totalCnt>"
        );
        for s in serials {
            body.push_str(&law_item(*s));
        }
        body.push_str("</LawSearch>");
        body
    }

    fn fetch_cfg(base: String, snapshot: PathBuf) -> FetchConfig {
        FetchConfig {
            oc: "DUMMY".into(),
            base_url: base,
            snapshot,
            reuse_from: None,
            rps: 20.0,
            workers: 2,
            limit: 0,
            list_only_override: false,
            include_nts: false,
            nts_rps: 5.0,
            nts_workers: 1,
            nts_max_consecutive_fails: 5,
            nts_limit: 0,
            nts_staging: None,
            nts_endpoints: NtsEndpointConfig {
                action_url: "http://127.0.0.1:1/unused".into(),
                law_prec_url: "http://127.0.0.1:1/unused".into(),
            },
        }
    }

    #[test]
    fn list_page_count_caps_huge_total_and_avoids_overflow() {
        assert_eq!(list_page_count(0, 0).unwrap(), 1);
        assert_eq!(list_page_count(100, 0).unwrap(), 1);
        assert_eq!(list_page_count(101, 0).unwrap(), 2);
        assert_eq!(list_page_count(usize::MAX, 150).unwrap(), 2);
        let err = list_page_count(usize::MAX, 0).unwrap_err().to_string();
        assert!(err.contains("exceeding limit"), "{err}");
        assert_eq!(list_page_count(MAX_LIST_PAGES * DISPLAY, 0).unwrap(), MAX_LIST_PAGES);
        assert!(list_page_count(MAX_LIST_PAGES * DISPLAY + 1, 0).is_err());
    }

    #[tokio::test]
    async fn rejects_total_cnt_near_usize_max_instead_of_overflowing() {
        let huge = usize::MAX;
        let page1 = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><LawSearch><target>law</target><totalCnt>{huge}</totalCnt>{}</LawSearch>",
            law_item(1)
        );
        let (base, srv) = spawn_list_server(vec![page1]).await;
        let tmp = std::env::temp_dir().join(format!("klaw_910_huge_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let cfg = fetch_cfg(base, tmp.join("snap"));
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(20.0));
        let status = Arc::new(StatusStore::new(&cfg.snapshot));
        std::fs::create_dir_all(&cfg.snapshot).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let err = run_target(&client, &limiter, &status, &cfg, find_target("law").unwrap(), &shutdown)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exceeding limit"), "{err}");
        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn rejects_distributed_duplicates_over_count_and_zero_total_pages() {
        // 1) totalCnt=200, 1페이지 100건, 2페이지가 기존 99건 + 신규 1건 -> 99건이 조용히 빠지던 경계 (#767)
        let p1: Vec<usize> = (1..=100).collect();
        let mut p2: Vec<usize> = (2..=100).collect();
        p2.push(101);
        let (base, srv) = spawn_list_server(vec![law_page(200, &p1), law_page(200, &p2)]).await;
        let tmp = std::env::temp_dir().join(format!("klaw_767_dup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let cfg = fetch_cfg(base, tmp.join("snap"));
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(20.0));
        let status = Arc::new(StatusStore::new(&cfg.snapshot));
        std::fs::create_dir_all(&cfg.snapshot).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let err = run_target(&client, &limiter, &status, &cfg, find_target("law").unwrap(), &shutdown)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("unique mismatch"),
            "distributed duplicate must be rejected: {err}"
        );
        srv.abort();

        // 2) totalCnt=0 인데 항목 3건 (#767)
        let (base, srv) = spawn_list_server(vec![law_page(0, &[1, 2, 3])]).await;
        let cfg = fetch_cfg(base, tmp.join("snap2"));
        let status = Arc::new(StatusStore::new(&cfg.snapshot));
        std::fs::create_dir_all(&cfg.snapshot).unwrap();
        let err = run_target(&client, &limiter, &status, &cfg, find_target("law").unwrap(), &shutdown)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("expected 0"),
            "totalCnt=0 with items must be rejected: {err}"
        );
        srv.abort();

        // 3) totalCnt=2 인데 unique 4건 (#767)
        let (base, srv) = spawn_list_server(vec![law_page(2, &[1, 2, 3, 4])]).await;
        let cfg = fetch_cfg(base, tmp.join("snap3"));
        let status = Arc::new(StatusStore::new(&cfg.snapshot));
        std::fs::create_dir_all(&cfg.snapshot).unwrap();
        let err = run_target(&client, &limiter, &status, &cfg, find_target("law").unwrap(), &shutdown)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("expected 2"),
            "over-count must be rejected: {err}"
        );
        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn catalog_item(serial: &str) -> CatalogItem {
        CatalogItem {
            serial: serial.to_string(),
            body_id: None,
            law_id: format!("9{serial:0>5}"),
            name: format!("법{serial}"),
            kind: "법률".to_string(),
            eff: "20260101".to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        }
    }

    fn reassemble_with(
        pages: Vec<Vec<CatalogItem>>,
        allow_metadata_differing_duplicates: bool,
    ) -> Result<ReassembledList> {
        let n = pages.len();
        let map: HashMap<usize, Vec<CatalogItem>> =
            pages.into_iter().enumerate().map(|(i, p)| (i + 1, p)).collect();
        reassemble_list_pages("law", n, map, allow_metadata_differing_duplicates)
    }

    fn reassemble(pages: Vec<Vec<CatalogItem>>) -> Result<ReassembledList> {
        reassemble_with(pages, false)
    }

    /// opt-in 타깃(lstrm·lsAbrv)처럼 같은 페이지 메타 상이 중복을 허용한다.
    fn reassemble_opt_in(pages: Vec<Vec<CatalogItem>>) -> Result<ReassembledList> {
        reassemble_with(pages, true)
    }

    #[test]
    fn identical_same_page_duplicate_is_deduped_and_validated() {
        // upstream 행 중복: 같은 페이지 안 완전 동일 행은 인접 여부와 무관하게 dedupe 한다 (#14).
        let list = reassemble(vec![vec![
            catalog_item("1"),
            catalog_item("1"),
            catalog_item("2"),
        ]])
        .unwrap();
        assert_eq!(list.items.len(), 2);
        assert_eq!(list.raw_total, 3);
        assert_eq!(
            list.identical_same_page_duplicates,
            vec![IdenticalDuplicate {
                serial: "1".to_string(),
                page: 1,
                position: 2,
            }]
        );
        assert_eq!(list.unallowable_duplicates, 0);
        validate_reassembled_list("law", 3, 1, DISPLAY, &list).unwrap();

        // 비인접 완전 동일 중복도 같은 페이지이면 dedupe 하고 validate 를 통과한다.
        let list = reassemble(vec![vec![
            catalog_item("1"),
            catalog_item("2"),
            catalog_item("1"),
        ]])
        .unwrap();
        assert_eq!(list.items.len(), 2);
        assert_eq!(list.raw_total, 3);
        assert_eq!(
            list.identical_same_page_duplicates,
            vec![IdenticalDuplicate {
                serial: "1".to_string(),
                page: 1,
                position: 3,
            }]
        );
        assert_eq!(list.unallowable_duplicates, 0);
        assert_eq!(list.metadata_differing_duplicates.len(), 0);
        validate_reassembled_list("law", 3, 1, DISPLAY, &list).unwrap();

        // 3회 반복(인접·비인접 혼합)도 통과한다.
        let list = reassemble(vec![vec![
            catalog_item("1"),
            catalog_item("1"),
            catalog_item("1"),
            catalog_item("2"),
        ]])
        .unwrap();
        assert_eq!(list.items.len(), 2);
        assert_eq!(list.identical_same_page_duplicates.len(), 2);
        validate_reassembled_list("law", 4, 1, DISPLAY, &list).unwrap();
        let list = reassemble(vec![vec![
            catalog_item("1"),
            catalog_item("2"),
            catalog_item("1"),
            catalog_item("1"),
        ]])
        .unwrap();
        assert_eq!(list.items.len(), 2);
        assert_eq!(list.identical_same_page_duplicates.len(), 2);
        validate_reassembled_list("law", 4, 1, DISPLAY, &list).unwrap();
    }

    #[test]
    fn cross_page_identical_duplicates_are_unallowable() {
        // 페이지 경계 중복(앞 페이지 마지막 = 다음 페이지 첫 행)은 동일하더라도
        // offset 이동 서명이라 허용하지 않는다.
        let list = reassemble(vec![
            vec![catalog_item("1"), catalog_item("2")],
            vec![catalog_item("2"), catalog_item("3")],
        ])
        .unwrap();
        assert_eq!(list.identical_same_page_duplicates.len(), 0);
        assert_eq!(list.unallowable_duplicates, 1);
        let err = validate_reassembled_list("law", 4, 2, 2, &list)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unique mismatch"), "{err}");
        assert!(err.contains("1 unallowable duplicates"), "{err}");
        assert!(err.contains("first unallowable: 2 at page 2 position 1"), "{err}");

        // 비경계 횡단 동일 중복(다른 페이지에서 재등장)도 거부한다.
        let list = reassemble(vec![
            vec![catalog_item("1"), catalog_item("2"), catalog_item("3")],
            vec![catalog_item("4"), catalog_item("1"), catalog_item("5")],
        ])
        .unwrap();
        assert_eq!(list.identical_same_page_duplicates.len(), 0);
        assert_eq!(list.unallowable_duplicates, 1);
        let err = validate_reassembled_list("law", 6, 2, 3, &list)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unique mismatch"), "{err}");
        assert!(err.contains("1 unallowable duplicates"), "{err}");
        assert!(err.contains("first unallowable: 1 at page 2 position 2"), "{err}");
    }

    #[test]
    fn metadata_differing_duplicate_requires_opt_in() {
        // 비 opt-in 타깃: 기관 등 보조 필드만 달라도 완전 동일이 아니므로 메타 상이 중복으로 거부한다.
        let mut aux_dup = catalog_item("1");
        aux_dup.org_name = Some("다른기관".to_string());
        let err = reassemble(vec![vec![catalog_item("1"), aux_dup, catalog_item("2")]])
            .unwrap_err()
            .to_string();
        assert!(err.contains("different metadata"), "{err}");
        assert!(err.contains("differing fields: org_name"), "{err}");
        assert!(err.contains("on page 1 position 2"), "{err}");

        // 비 opt-in 타깃: 핵심 메타가 다른 중복도 기존대로 즉시 거부한다.
        let mut dup = catalog_item("1");
        dup.eff = "20260202".to_string();
        let err = reassemble(vec![vec![catalog_item("1"), dup]])
            .unwrap_err()
            .to_string();
        assert!(err.contains("different metadata"), "{err}");
        assert!(err.contains("differing fields: eff"), "{err}");

        // opt-in 타깃: 같은 페이지 안 메타 상이 중복은 첫 행을 유지하고 상이 필드를 기록한다.
        let mut dup = catalog_item("1");
        dup.name = "다른법".to_string();
        dup.org_name = Some("다른기관".to_string());
        let list = reassemble_opt_in(vec![vec![catalog_item("1"), dup, catalog_item("2")]]).unwrap();
        assert_eq!(list.items.len(), 2);
        assert_eq!(list.items[0].name, "법1");
        assert_eq!(list.items[0].org_name, None);
        assert_eq!(list.raw_total, 3);
        assert_eq!(list.identical_same_page_duplicates.len(), 0);
        assert_eq!(list.unallowable_duplicates, 0);
        assert_eq!(
            list.metadata_differing_duplicates,
            vec![MetadataDifferingDuplicate {
                serial: "1".to_string(),
                page: 1,
                position: 2,
                fields: vec!["name", "org_name"],
            }]
        );
        validate_reassembled_list("law", 3, 1, DISPLAY, &list).unwrap();

        // opt-in이어도 페이지 횡단 메타 상이 중복은 거부한다.
        let mut cross = catalog_item("2");
        cross.name = "다른법".to_string();
        let err = reassemble_opt_in(vec![
            vec![catalog_item("1"), catalog_item("2")],
            vec![cross, catalog_item("3")],
        ])
        .unwrap_err()
        .to_string();
        assert!(err.contains("different metadata"), "{err}");
        assert!(err.contains("from first row on page 1"), "{err}");
        assert!(err.contains("differing fields: name"), "{err}");
    }

    #[test]
    fn opt_in_cross_page_name_variant_duplicate_is_deduped_and_recorded() {
        // lstrm 실측 형태: 이름순 목록에서 띄어쓰기 변형 행이 페이지 경계를 넘어
        // 재등장한다. opt-in 타깃에서는 첫 행을 유지하고 초과 행을 기록한다 (#14).
        let mut first = catalog_item("1");
        first.name = "2차 피해".to_string();
        let mut variant = catalog_item("1");
        variant.name = "2차피해".to_string();
        variant.kind = "011402".to_string();
        let list = reassemble_opt_in(vec![
            vec![catalog_item("9"), first],
            vec![variant, catalog_item("2")],
        ])
        .unwrap();
        assert_eq!(list.items.len(), 3);
        assert_eq!(list.items[1].name, "2차 피해");
        assert_eq!(list.unallowable_duplicates, 0);
        assert_eq!(
            list.metadata_differing_duplicates,
            vec![MetadataDifferingDuplicate {
                serial: "1".to_string(),
                page: 2,
                position: 1,
                fields: vec!["name", "kind"],
            }]
        );
        validate_reassembled_list("lstrm", 4, 2, 2, &list).unwrap();

        // 가운뎃점 변형이 여러 페이지 뒤에 재등장해도 같은 규칙으로 기록한다
        // (2026-12-31 실측 최대 거리 10페이지).
        let mut first = catalog_item("1");
        first.name = "교육ㆍ훈련".to_string();
        let mut variant = catalog_item("1");
        variant.name = "교육훈련".to_string();
        let list = reassemble_opt_in(vec![
            vec![first, catalog_item("2")],
            vec![catalog_item("3"), catalog_item("4")],
            vec![catalog_item("5"), variant],
        ])
        .unwrap();
        assert_eq!(list.items.len(), 5);
        assert_eq!(list.metadata_differing_duplicates.len(), 1);
        assert_eq!(list.metadata_differing_duplicates[0].page, 3);
        validate_reassembled_list("lstrm", 6, 3, 2, &list).unwrap();

        // 비 opt-in 타깃의 횡단 이름 변형은 종전대로 거부한다.
        let mut first = catalog_item("1");
        first.name = "2차 피해".to_string();
        let mut variant = catalog_item("1");
        variant.name = "2차피해".to_string();
        let err = reassemble(vec![vec![first], vec![variant]])
            .unwrap_err()
            .to_string();
        assert!(err.contains("different metadata"), "{err}");

        // opt-in이어도 eff 가 함께 다르면 거부한다(어느 판본이 참인지 모름).
        let mut first = catalog_item("1");
        first.name = "2차 피해".to_string();
        let mut variant = catalog_item("1");
        variant.name = "2차피해".to_string();
        variant.eff = "20260202".to_string();
        let err = reassemble_opt_in(vec![vec![first], vec![variant]])
            .unwrap_err()
            .to_string();
        assert!(err.contains("differing fields: name, eff"), "{err}");

        // opt-in이어도 이름이 표기 변형이 아닌 횡단 중복은 거부한다.
        let mut other_name = catalog_item("1");
        other_name.name = "다른용어".to_string();
        let err = reassemble_opt_in(vec![vec![catalog_item("1")], vec![other_name]])
            .unwrap_err()
            .to_string();
        assert!(err.contains("differing fields: name"), "{err}");

        // 이름이 같고 kind 만 다른 횡단 중복은 변형이 아니므로 거부한다.
        let mut kind_dup = catalog_item("1");
        kind_dup.kind = "011402".to_string();
        let err = reassemble_opt_in(vec![vec![catalog_item("1")], vec![kind_dup]])
            .unwrap_err()
            .to_string();
        assert!(err.contains("differing fields: kind"), "{err}");

        // 완전 동일 행의 횡단 재등장은 opt-in이어도 이동 서명이라 unallowable 이다.
        let list = reassemble_opt_in(vec![
            vec![catalog_item("1"), catalog_item("2")],
            vec![catalog_item("2"), catalog_item("3")],
        ])
        .unwrap();
        assert_eq!(list.unallowable_duplicates, 1);
        assert_eq!(list.metadata_differing_duplicates.len(), 0);

        // 변형으로 기록된 행이 다음 페이지에서 바이트 동일하게 재등장하면
        // 첫 행과 달라도 이동 서명이라 unallowable 이다.
        let mut first = catalog_item("1");
        first.name = "2차 피해".to_string();
        let mut variant = catalog_item("1");
        variant.name = "2차피해".to_string();
        let list = reassemble_opt_in(vec![
            vec![first, catalog_item("2")],
            vec![variant.clone(), catalog_item("3")],
            vec![variant, catalog_item("4")],
        ])
        .unwrap();
        assert_eq!(list.items.len(), 4);
        assert_eq!(list.metadata_differing_duplicates.len(), 1);
        assert_eq!(list.unallowable_duplicates, 1);
        assert_eq!(
            list.first_unallowable_duplicate.as_ref().map(|d| (d.page, d.position)),
            Some((3, 1))
        );
        assert!(validate_reassembled_list("lstrm", 6, 3, 2, &list).is_err());

        // 공백뿐인 이름은 정규화 결과가 비어 변형이 아니다(fail-closed).
        let mut blank = catalog_item("1");
        blank.name = " ".to_string();
        let mut blank2 = catalog_item("1");
        blank2.name = "   ".to_string();
        let err = reassemble_opt_in(vec![vec![blank], vec![blank2]])
            .unwrap_err()
            .to_string();
        assert!(err.contains("differing fields: name"), "{err}");
    }

    #[test]
    fn opt_in_metadata_differing_respects_raw_and_page_accounting() {
        let mut meta_dup = catalog_item("1");
        meta_dup.name = "다른법".to_string();

        // raw != totalCnt: 표준 페이지 정합은 맞아도 raw 가 totalCnt 와 다르면 거부한다.
        let list = reassemble_opt_in(vec![
            vec![catalog_item("1"), meta_dup.clone(), catalog_item("2")],
            vec![],
        ])
        .unwrap();
        let err = validate_reassembled_list("law", 2, 2, 3, &list)
            .unwrap_err()
            .to_string();
        assert!(err.contains("totalCnt mismatch"), "{err}");
        assert!(err.contains("collected 3 raw items"), "{err}");
        assert!(err.contains("1 metadata differing duplicates"), "{err}");

        // 페이지 행수 부정합은 거부한다.
        let list = reassemble_opt_in(vec![
            vec![catalog_item("1"), meta_dup.clone(), catalog_item("2")],
            vec![catalog_item("3")],
        ])
        .unwrap();
        let err = validate_reassembled_list("law", 5, 2, 3, &list)
            .unwrap_err()
            .to_string();
        assert!(err.contains("page 2 returned Some(1) items, expected 2"), "{err}");

        // 중복 회계 결합 양성: items + 동일중복 + 메타상이중복 == totalCnt 이면 통과한다.
        let list = reassemble_opt_in(vec![
            vec![
                catalog_item("1"),
                catalog_item("1"),
                meta_dup,
                catalog_item("2"),
                catalog_item("3"),
            ],
            vec![catalog_item("4"), catalog_item("5"), catalog_item("6")],
        ])
        .unwrap();
        assert_eq!(list.items.len(), 6);
        assert_eq!(list.identical_same_page_duplicates.len(), 1);
        assert_eq!(list.metadata_differing_duplicates.len(), 1);
        validate_reassembled_list("law", 8, 2, 5, &list).unwrap();
    }

    #[test]
    fn single_page_full_variant_is_accepted_with_and_without_duplicates() {
        // totalCnt=150 > DISPLAY(100): page 1 이 150행 전량, page 2 는 존재하며 0행이면 인정한다.
        let page1: Vec<CatalogItem> = (1..=150).map(|i| catalog_item(&i.to_string())).collect();
        let list = reassemble(vec![page1, Vec::new()]).unwrap();
        assert_eq!(list.items.len(), 150);
        validate_reassembled_list("law", 150, 2, DISPLAY, &list).unwrap();

        // 중복 회계 결합: page 1 의 150행 = 고유 144 + 같은 페이지 동일중복 5 + 메타 상이중복 1 (opt-in).
        let mut rows: Vec<CatalogItem> = (1..=144).map(|i| catalog_item(&i.to_string())).collect();
        for i in 1..=5 {
            rows.push(catalog_item(&i.to_string()));
        }
        let mut meta_dup = catalog_item("144");
        meta_dup.name = "다른법".to_string();
        rows.push(meta_dup);
        assert_eq!(rows.len(), 150);
        let list = reassemble_opt_in(vec![rows, Vec::new()]).unwrap();
        assert_eq!(list.items.len(), 144);
        assert_eq!(list.identical_same_page_duplicates.len(), 5);
        assert_eq!(list.metadata_differing_duplicates.len(), 1);
        assert_eq!(list.items[143].name, "법144");
        validate_reassembled_list("law", 150, 2, DISPLAY, &list).unwrap();
    }

    #[test]
    fn single_page_full_variants_are_rejected_when_remaining_pages_or_counts_break() {
        let page1: Vec<CatalogItem> = (1..=150).map(|i| catalog_item(&i.to_string())).collect();

        // 나머지 페이지에 1행이라도 있으면 거부한다.
        let list = reassemble(vec![page1.clone(), vec![catalog_item("151")]]).unwrap();
        let err = validate_reassembled_list("law", 150, 2, DISPLAY, &list)
            .unwrap_err()
            .to_string();
        assert!(err.contains("single-page-full variant rejected"), "{err}");
        assert!(err.contains("page 2 returned 1 items, expected 0"), "{err}");

        // page 1 < totalCnt 이고 나머지가 0행이면 거부한다.
        let short: Vec<CatalogItem> = (1..=120).map(|i| catalog_item(&i.to_string())).collect();
        let list = reassemble(vec![short, Vec::new()]).unwrap();
        let err = validate_reassembled_list("law", 150, 2, DISPLAY, &list)
            .unwrap_err()
            .to_string();
        assert!(err.contains("page 1 returned Some(120) items, expected 100"), "{err}");

        // 나머지 페이지가 누락(None)되면 거부한다.
        let mut map: HashMap<usize, Vec<CatalogItem>> = HashMap::new();
        map.insert(1, page1);
        let list = reassemble_list_pages("law", 2, map, false).unwrap();
        let err = validate_reassembled_list("law", 150, 2, DISPLAY, &list)
            .unwrap_err()
            .to_string();
        assert!(err.contains("single-page-full variant rejected"), "{err}");
        assert!(err.contains("page 2 is missing"), "{err}");
    }

    #[test]
    fn metadata_differing_status_serials_truncate_at_100_with_flag() {
        let dup_count = MAX_STATUS_DUPLICATE_SERIALS;
        let mk_meta_dup_pages = |pairs: usize| -> Vec<Vec<CatalogItem>> {
            let mut rows = Vec::with_capacity(pairs * 2);
            for i in 1..=pairs {
                let s = i.to_string();
                rows.push(catalog_item(&s));
                let mut dup = catalog_item(&s);
                dup.name = format!("다른법{s}");
                rows.push(dup);
            }
            rows.chunks(DISPLAY).map(|c| c.to_vec()).collect()
        };
        let expected_first_100: Vec<serde_json::Value> = (1..=dup_count)
            .map(|i| serde_json::Value::String(i.to_string()))
            .collect();

        // 100건 경계: truncated=false, 첫 100개 순서 고정.
        let pages_100 = mk_meta_dup_pages(dup_count);
        let list = reassemble_opt_in(pages_100.clone()).unwrap();
        assert_eq!(list.metadata_differing_duplicates.len(), dup_count);
        assert_eq!(list.identical_same_page_duplicates.len(), 0);
        validate_reassembled_list("law", dup_count * 2, pages_100.len(), DISPLAY, &list).unwrap();
        let fields = ListCollection {
            items: list.items,
            identical_same_page_duplicates: list.identical_same_page_duplicates,
            metadata_differing_duplicates: list.metadata_differing_duplicates,
            unallowable_duplicates: list.unallowable_duplicates,
        }
        .duplicate_status_fields();
        assert_eq!(fields["list_metadata_differing_duplicates"], 100);
        assert_eq!(
            fields["list_metadata_differing_duplicate_serials_truncated"],
            false
        );
        assert_eq!(
            fields["list_metadata_differing_duplicate_serials"],
            serde_json::Value::Array(expected_first_100.clone())
        );
        let recorded = fields["list_metadata_differing_duplicate_fields"]
            .as_array()
            .unwrap();
        assert_eq!(recorded.len(), 100);
        assert_eq!(recorded[0]["serial"], "1");
        assert_eq!(recorded[0]["page"], 1);
        assert_eq!(recorded[0]["position"], 2);
        assert_eq!(recorded[0]["fields"], serde_json::json!(["name"]));
        assert_eq!(recorded[99]["serial"], "100");

        // 101건 경계: truncated=true, 첫 100개 순서 고정.
        let pages_101 = mk_meta_dup_pages(dup_count + 1);
        let list = reassemble_opt_in(pages_101.clone()).unwrap();
        assert_eq!(list.metadata_differing_duplicates.len(), dup_count + 1);
        validate_reassembled_list("law", (dup_count + 1) * 2, pages_101.len(), DISPLAY, &list)
            .unwrap();
        let fields = ListCollection {
            items: list.items,
            identical_same_page_duplicates: list.identical_same_page_duplicates,
            metadata_differing_duplicates: list.metadata_differing_duplicates,
            unallowable_duplicates: list.unallowable_duplicates,
        }
        .duplicate_status_fields();
        assert_eq!(fields["list_metadata_differing_duplicates"], 101);
        assert_eq!(
            fields["list_metadata_differing_duplicate_serials_truncated"],
            true
        );
        assert_eq!(
            fields["list_metadata_differing_duplicate_serials"],
            serde_json::Value::Array(expected_first_100)
        );
        assert_eq!(
            fields["list_metadata_differing_duplicate_fields"]
                .as_array()
                .unwrap()
                .len(),
            100
        );
    }

    #[tokio::test]
    async fn identical_same_page_duplicate_list_completes_and_is_recorded_in_status() {
        // totalCnt=3 인데 같은 페이지 동일 중복 1건이라 unique=2 인 목록 (#14 실측 형태).
        let (base, srv) = spawn_list_server(vec![law_page(3, &[1, 1, 2])]).await;
        let tmp = std::env::temp_dir().join(format!("klaw_14_adj_dup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let mut cfg = fetch_cfg(base, tmp.join("snap"));
        cfg.list_only_override = true;
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(20.0));
        let status = Arc::new(StatusStore::new(&cfg.snapshot));
        std::fs::create_dir_all(&cfg.snapshot).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("law").unwrap(),
            &shutdown,
        )
        .await
        .unwrap();
        let catalog = std::fs::read_to_string(cfg.snapshot.join("law/catalog.jsonl")).unwrap();
        assert_eq!(catalog.lines().count(), 2);
        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cfg.snapshot.join("status.json")).unwrap())
                .unwrap();
        assert_eq!(st["law"]["phase"], "done_list_only");
        assert_eq!(st["law"]["total"], 2);
        assert_eq!(st["law"]["list_identical_same_page_duplicates"], 1);
        assert_eq!(
            st["law"]["list_identical_same_page_duplicate_serials"],
            serde_json::json!(["1"])
        );
        assert_eq!(
            st["law"]["list_identical_same_page_duplicate_serials_truncated"],
            false
        );
        // 레거시 별칭은 새 키와 같은 값을 유지한다.
        assert_eq!(st["law"]["list_identical_adjacent_duplicates"], 1);
        assert_eq!(
            st["law"]["list_identical_adjacent_duplicate_serials"],
            serde_json::json!(["1"])
        );
        assert_eq!(
            st["law"]["list_identical_adjacent_duplicate_serials_truncated"],
            false
        );
        assert_eq!(st["law"]["list_metadata_differing_duplicates"], 0);
        assert_eq!(
            st["law"]["list_metadata_differing_duplicate_serials"],
            serde_json::json!([])
        );
        assert_eq!(
            st["law"]["list_metadata_differing_duplicate_serials_truncated"],
            false
        );
        assert_eq!(
            st["law"]["list_metadata_differing_duplicate_fields"],
            serde_json::json!([])
        );
        assert_eq!(st["law"]["list_unallowable_duplicates"], 0);
        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn opt_in_metadata_differing_target_completes_and_non_opt_in_rejects() {
        // lsAbrv(opt-in)와 law(비 opt-in)에 같은 모양의 메타 상이 중복 목록을 넣는다 (#14).
        let ls_abrv_item = |serial: &str, name: &str| {
            format!(
                "<law><법령일련번호>{serial}</법령일련번호><법령ID>9{serial:0>5}</법령ID><법령명한글>{name}</법령명한글><법령구분명>법률</법령구분명><법령약칭명>법</법령약칭명><시행일자>20260101</시행일자></law>"
            )
        };
        let page = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><LawSearch><totalCnt>3</totalCnt>{}{}{}</LawSearch>",
            ls_abrv_item("1", "법1"),
            ls_abrv_item("1", "다른법"),
            ls_abrv_item("2", "법2")
        );

        // 양성: opt-in 타깃 lsAbrv 는 첫 행을 유지하고 메타 상이 중복을 status 에 기록한 뒤 완료한다.
        let (base, srv) = spawn_list_server(vec![page.clone()]).await;
        let tmp = std::env::temp_dir().join(format!("klaw_14_optin_dup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let mut cfg = fetch_cfg(base, tmp.join("snap"));
        cfg.list_only_override = true;
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(20.0));
        let status = Arc::new(StatusStore::new(&cfg.snapshot));
        std::fs::create_dir_all(&cfg.snapshot).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("lsAbrv").unwrap(),
            &shutdown,
        )
        .await
        .unwrap();
        let catalog =
            std::fs::read_to_string(cfg.snapshot.join("lsAbrv/catalog.jsonl")).unwrap();
        assert_eq!(catalog.lines().count(), 2);
        let first: serde_json::Value =
            serde_json::from_str(catalog.lines().next().unwrap()).unwrap();
        assert_eq!(first["name"], "법1", "첫 행(first)이 유지돼야 한다");
        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cfg.snapshot.join("status.json")).unwrap())
                .unwrap();
        assert_eq!(st["lsAbrv"]["phase"], "done_list_only");
        assert_eq!(st["lsAbrv"]["total"], 2);
        assert_eq!(st["lsAbrv"]["list_metadata_differing_duplicates"], 1);
        assert_eq!(
            st["lsAbrv"]["list_metadata_differing_duplicate_serials"],
            serde_json::json!(["1"])
        );
        assert_eq!(
            st["lsAbrv"]["list_metadata_differing_duplicate_serials_truncated"],
            false
        );
        assert_eq!(
            st["lsAbrv"]["list_metadata_differing_duplicate_fields"],
            serde_json::json!([{"serial": "1", "page": 1, "position": 2, "fields": ["name"]}])
        );
        assert_eq!(st["lsAbrv"]["list_identical_same_page_duplicates"], 0);
        assert_eq!(st["lsAbrv"]["list_unallowable_duplicates"], 0);
        srv.abort();

        // 음성: 비 opt-in 타깃 law 는 같은 메타 상이 중복을 거부한다.
        let (base, srv) = spawn_list_server(vec![page]).await;
        let cfg = fetch_cfg(base, tmp.join("snap_law"));
        let status = Arc::new(StatusStore::new(&cfg.snapshot));
        std::fs::create_dir_all(&cfg.snapshot).unwrap();
        let mut cfg = cfg;
        cfg.list_only_override = true;
        let err = run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("law").unwrap(),
            &shutdown,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("different metadata"), "{err}");
        assert!(err.contains("differing fields: name"), "{err}");
        assert!(!cfg.snapshot.join("law/catalog.jsonl").exists());
        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn single_page_full_list_completes_and_rejects_extra_remaining_rows() {
        let all: Vec<usize> = (1..=150).collect();
        // 양성: totalCnt=150 > DISPLAY 인데 page 1 이 150행 전량이고 page 2 가 0행이면 완료한다.
        let (base, srv) =
            spawn_list_server(vec![law_page(150, &all), law_page(150, &[])]).await;
        let tmp = std::env::temp_dir().join(format!("klaw_14_spfull_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let mut cfg = fetch_cfg(base, tmp.join("snap"));
        cfg.list_only_override = true;
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(20.0));
        let status = Arc::new(StatusStore::new(&cfg.snapshot));
        std::fs::create_dir_all(&cfg.snapshot).unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("law").unwrap(),
            &shutdown,
        )
        .await
        .unwrap();
        let catalog = std::fs::read_to_string(cfg.snapshot.join("law/catalog.jsonl")).unwrap();
        assert_eq!(catalog.lines().count(), 150);
        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cfg.snapshot.join("status.json")).unwrap())
                .unwrap();
        assert_eq!(st["law"]["phase"], "done_list_only");
        assert_eq!(st["law"]["total"], 150);
        assert_eq!(st["law"]["list_unallowable_duplicates"], 0);
        srv.abort();

        // 음성: page 1 이 전량이어도 page 2 에 1행이 있으면 거부한다.
        let (base, srv) =
            spawn_list_server(vec![law_page(150, &all), law_page(150, &[151])]).await;
        let mut cfg = fetch_cfg(base, tmp.join("snap_bad"));
        cfg.list_only_override = true;
        let status = Arc::new(StatusStore::new(&cfg.snapshot));
        std::fs::create_dir_all(&cfg.snapshot).unwrap();
        let err = run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("law").unwrap(),
            &shutdown,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("single-page-full variant rejected"), "{err}");
        assert!(err.contains("expected 0"), "{err}");
        assert!(!cfg.snapshot.join("law/catalog.jsonl").exists());
        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn identical_same_page_duplicate_status_serial_list_truncates_at_100_with_flag() {
        // #101 validNB4 + #103 validNB2/3: status 에 싣는 중복 serial 목록은
        // 관측 순서 기준 첫 100건까지이고, 중복 개수와 unallowable 개수는 항상
        // 정확히 남기며 101건부터 truncated=true 로 표시한다(순서·비0 경계 고정).
        let dup_count = MAX_STATUS_DUPLICATE_SERIALS;
        let mk_dup_pages = |pairs: usize| -> Vec<Vec<CatalogItem>> {
            let mut rows = Vec::with_capacity(pairs * 2);
            for i in 1..=pairs {
                let s = i.to_string();
                rows.push(catalog_item(&s));
                rows.push(catalog_item(&s));
            }
            rows.chunks(DISPLAY).map(|c| c.to_vec()).collect()
        };
        let expected_first_100: Vec<serde_json::Value> = (1..=dup_count)
            .map(|i| serde_json::Value::String(i.to_string()))
            .collect();

        // 100건 경계(음성 절단 대조): 서로 다른 같은 페이지 동일 중복 쌍 1..=100 (totalCnt 200, 2페이지).
        let pages_100 = mk_dup_pages(dup_count);
        let list = reassemble(pages_100.clone()).unwrap();
        assert_eq!(list.identical_same_page_duplicates.len(), dup_count);
        validate_reassembled_list("law", dup_count * 2, pages_100.len(), DISPLAY, &list).unwrap();
        let fields = ListCollection {
            items: list.items,
            identical_same_page_duplicates: list.identical_same_page_duplicates,
            metadata_differing_duplicates: list.metadata_differing_duplicates,
            unallowable_duplicates: list.unallowable_duplicates,
        }
        .duplicate_status_fields();
        assert_eq!(fields["list_identical_same_page_duplicates"], 100);
        assert_eq!(
            fields["list_identical_same_page_duplicate_serials_truncated"],
            false
        );
        assert_eq!(
            fields["list_identical_same_page_duplicate_serials"],
            serde_json::Value::Array(expected_first_100.clone())
        );
        // 레거시 별칭은 같은 값·같은 절단 여부를 유지한다.
        assert_eq!(fields["list_identical_adjacent_duplicates"], 100);
        assert_eq!(
            fields["list_identical_adjacent_duplicate_serials_truncated"],
            false
        );
        assert_eq!(
            fields["list_identical_adjacent_duplicate_serials"],
            serde_json::Value::Array(expected_first_100.clone())
        );
        assert_eq!(fields["list_metadata_differing_duplicates"], 0);
        assert_eq!(
            fields["list_metadata_differing_duplicate_fields"],
            serde_json::json!([])
        );
        assert_eq!(fields["list_unallowable_duplicates"], 0);

        // 101건 경계(양성 절단·관측 순서 고정): 쌍 1..=101 (totalCnt 202, 3페이지).
        // 역순(.rev())이나 앞 요소 누락(.skip(1))이면 1..=100 배열 비교에서 즉시 실패한다.
        let pages_101 = mk_dup_pages(dup_count + 1);
        let list = reassemble(pages_101.clone()).unwrap();
        assert_eq!(list.identical_same_page_duplicates.len(), dup_count + 1);
        validate_reassembled_list("law", (dup_count + 1) * 2, pages_101.len(), DISPLAY, &list)
            .unwrap();
        let fields = ListCollection {
            items: list.items,
            identical_same_page_duplicates: list.identical_same_page_duplicates,
            metadata_differing_duplicates: list.metadata_differing_duplicates,
            unallowable_duplicates: list.unallowable_duplicates,
        }
        .duplicate_status_fields();
        assert_eq!(fields["list_identical_same_page_duplicates"], 101);
        assert_eq!(
            fields["list_identical_same_page_duplicate_serials_truncated"],
            true
        );
        assert_eq!(
            fields["list_identical_same_page_duplicate_serials"],
            serde_json::Value::Array(expected_first_100.clone())
        );
        assert_eq!(fields["list_identical_adjacent_duplicates"], 101);
        assert_eq!(
            fields["list_identical_adjacent_duplicate_serials_truncated"],
            true
        );
        assert_eq!(fields["list_unallowable_duplicates"], 0);

        // 비0 unallowable_duplicates 전파 고정 (#103 validNB2): 페이지 횡단 동일 중복 2건은
        // unallowable_duplicates=2 로 기록되고 limit=0 정합 검증에서는 거부된다.
        // 페이지 1 의 같은 페이지 동일 중복 1건은 identical_same_page_duplicates=1 로 따로 센다.
        let unallow_list = reassemble(vec![
            vec![catalog_item("10"), catalog_item("10"), catalog_item("20")],
            vec![catalog_item("10"), catalog_item("20"), catalog_item("30")],
        ])
        .unwrap();
        assert_eq!(unallow_list.identical_same_page_duplicates.len(), 1);
        assert_eq!(unallow_list.unallowable_duplicates, 2);
        let err = validate_reassembled_list("law", 6, 2, 3, &unallow_list)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unique mismatch"), "{err}");
        assert!(err.contains("2 unallowable duplicates"), "{err}");
        assert!(err.contains("first unallowable: 10 at page 2 position 1"), "{err}");
        let unallow_fields = ListCollection {
            items: unallow_list.items,
            identical_same_page_duplicates: unallow_list.identical_same_page_duplicates,
            metadata_differing_duplicates: unallow_list.metadata_differing_duplicates,
            unallowable_duplicates: unallow_list.unallowable_duplicates,
        }
        .duplicate_status_fields();
        assert_eq!(unallow_fields["list_identical_same_page_duplicates"], 1);
        assert_eq!(
            unallow_fields["list_identical_same_page_duplicate_serials"],
            serde_json::json!(["10"])
        );
        assert_eq!(
            unallow_fields["list_identical_adjacent_duplicate_serials"],
            serde_json::json!(["10"])
        );
        assert_eq!(unallow_fields["list_unallowable_duplicates"], 2);
    }

    #[tokio::test]
    async fn duplicate_status_fields_are_present_in_body_and_final_status_payloads() {
        // #101 validNB5: 목록 중복 필드는 중간 body 단계 페이로드와 최종 status
        // 페이로드 양쪽에 실려야 한다(목록 전용 경로는 기존 테스트가 고정).
        // 본문 응답을 잠가 두고 body 단계 status.json 을 직접 관찰한다.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/DRF");
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let gate_srv = gate.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let gate = gate_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path_q = req
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("");
                    let parsed = Url::parse(&format!("http://localhost{path_q}")).unwrap();
                    let qp: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
                    let body = if parsed.path().ends_with("lawSearch.do") {
                        law_page(3, &[1, 1, 2])
                    } else {
                        // 테스트가 body 단계 status 를 확인할 때까지 본문 요청을 잠근다.
                        let _permit = gate.acquire().await.unwrap();
                        let mst = qp.get("MST").map(String::as_str).unwrap_or("");
                        format!(
                            r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보><법령일련번호>{mst}</법령일련번호><법령ID>9{mst:0>5}</법령ID><법종구분>법률</법종구분><시행일자>20260101</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조 목적</조문내용></조문단위></조문></법령>"#
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let tmp = std::env::temp_dir().join(format!("klaw_14_dup_payload_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let cfg = fetch_cfg(base, tmp.join("snap"));
        std::fs::create_dir_all(&cfg.snapshot).unwrap();
        let status_path = cfg.snapshot.join("status.json");
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(20.0));
        let status = Arc::new(StatusStore::new(&cfg.snapshot));
        let shutdown = Arc::new(AtomicBool::new(false));
        let spec = find_target("law").unwrap();

        let observe = async {
            let mut seen = None;
            for _ in 0..500 {
                if let Ok(raw) = std::fs::read(&status_path) {
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw) {
                        if v["law"]["phase"] == "body" {
                            seen = Some(v);
                            break;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            seen.expect("body 단계 status 가 기록되지 않았다")
        };
        let (result, body_st) = tokio::join!(
            run_target(&client, &limiter, &status, &cfg, spec, &shutdown),
            async {
                let body_st = observe.await;
                // 본문 페이로드 확인을 마친 뒤 잠긴 본문 요청을 모두 푼다.
                gate.add_permits(8);
                body_st
            }
        );
        result.unwrap();
        assert_eq!(body_st["law"]["list_identical_same_page_duplicates"], 1);
        assert_eq!(
            body_st["law"]["list_identical_same_page_duplicate_serials"],
            serde_json::json!(["1"])
        );
        assert_eq!(
            body_st["law"]["list_identical_same_page_duplicate_serials_truncated"],
            false
        );
        assert_eq!(body_st["law"]["list_identical_adjacent_duplicates"], 1);
        assert_eq!(
            body_st["law"]["list_identical_adjacent_duplicate_serials"],
            serde_json::json!(["1"])
        );
        assert_eq!(
            body_st["law"]["list_identical_adjacent_duplicate_serials_truncated"],
            false
        );
        assert_eq!(body_st["law"]["list_metadata_differing_duplicates"], 0);
        assert_eq!(body_st["law"]["list_unallowable_duplicates"], 0);

        let final_st: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&status_path).unwrap()).unwrap();
        assert_eq!(final_st["law"]["phase"], "done");
        assert_eq!(final_st["law"]["list_identical_same_page_duplicates"], 1);
        assert_eq!(
            final_st["law"]["list_identical_same_page_duplicate_serials"],
            serde_json::json!(["1"])
        );
        assert_eq!(
            final_st["law"]["list_identical_same_page_duplicate_serials_truncated"],
            false
        );
        assert_eq!(final_st["law"]["list_identical_adjacent_duplicates"], 1);
        assert_eq!(
            final_st["law"]["list_identical_adjacent_duplicate_serials"],
            serde_json::json!(["1"])
        );
        assert_eq!(
            final_st["law"]["list_identical_adjacent_duplicate_serials_truncated"],
            false
        );
        assert_eq!(final_st["law"]["list_metadata_differing_duplicates"], 0);
        assert_eq!(final_st["law"]["list_unallowable_duplicates"], 0);
        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn periodic_body_progress_and_limited_unallowable_duplicates_preserve_status_fields() {
        // #103 validNB1/2: 본문 루프 내 중간 진행률 status.update(200건 주기 또는
        // total_to_fetch 완료 직후 NTS 단계 진입 전)가 target 객체를 덮어쓸 때도
        // 목록 중복 필드(비0 list_unallowable_duplicates 포함)가 유실되지 않아야
        // 하며, limit=0(무제한 수집)에서는 허용되지 않는 페이지 횡단 동일 중복이
        // 거부되어야 한다 (#14).
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // totalCnt=103: page 1 은 100행(같은 페이지 동일 중복 1건: serial 1),
        // page 2 는 3행(serial 99 가 page 1 에서 재등장 = 페이지 횡단 동일 중복 1건,
        // 100·101 신규). serial 50 은 NTS 라우트(원천 국세법령정보시스템)다.
        let prec_item = |serial: &str, name: &str, nts: bool| -> String {
            if nts {
                format!("<prec><판례일련번호>{serial}</판례일련번호><사건명>{name}</사건명><사건번호>2025두2</사건번호><선고일자>20250102</선고일자><데이터출처명>국세법령정보시스템</데이터출처명><사건종류명>일반행정</사건종류명><사건종류코드>400107</사건종류코드></prec>")
            } else {
                format!("<prec><판례일련번호>{serial}</판례일련번호><사건명>{name}</사건명><사건번호>2025다1</사건번호><선고일자>20250101</선고일자><데이터출처명>대법원</데이터출처명><사건종류명>민사</사건종류명><사건종류코드>400101</사건종류코드></prec>")
            }
        };
        let row = |s: &str| prec_item(s, &format!("A{s}"), false);
        let mut page1_rows = vec![row("1"), row("1")];
        for i in 2..=49 {
            page1_rows.push(row(&i.to_string()));
        }
        page1_rows.push(prec_item("50", "B", true));
        for i in 51..=99 {
            page1_rows.push(row(&i.to_string()));
        }
        assert_eq!(page1_rows.len(), 100);
        let page2_rows = vec![row("99"), row("100"), row("101")];
        let make_page = |rows: &[String]| {
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecSearch><totalCnt>103</totalCnt>{}</PrecSearch>",
                rows.join("")
            )
        };
        let prec_pages = Arc::new(vec![make_page(&page1_rows), make_page(&page2_rows)]);

        let drf_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let drf_addr = drf_listener.local_addr().unwrap();
        let drf_base = format!("http://{drf_addr}/DRF");
        let drf_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = drf_listener.accept().await else {
                    break;
                };
                let pages = prec_pages.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path_q = req
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("");
                    let parsed = Url::parse(&format!("http://localhost{path_q}")).unwrap();
                    let qp: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
                    let body = if parsed.path().ends_with("lawSearch.do") {
                        let pg: usize = qp
                            .get("page")
                            .and_then(|p| p.parse().ok())
                            .unwrap_or(1);
                        pages.get(pg.saturating_sub(1)).cloned().unwrap_or_default()
                    } else {
                        let id = qp.get("ID").map(String::as_str).unwrap_or("");
                        format!(
                            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><판례정보일련번호>{id}</판례정보일련번호><사건명>A{id}</사건명><사건번호>2025다1</사건번호><선고일자>20250101</선고일자><판례내용>충분한 판례 본문 내용입니다. 012345678901234567890123456789</판례내용></PrecService>"
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let nts_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let nts_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let nts_addr = nts_listener.local_addr().unwrap();
        let nts_gate_srv = nts_gate.clone();
        let nts_srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = nts_listener.accept().await else {
                    break;
                };
                let gate = nts_gate_srv.clone();
                tokio::spawn(async move {
                    let _permit = gate.acquire().await.unwrap();
                    let mut raw: Vec<u8> = Vec::new();
                    let mut chunk = vec![0u8; 4096];
                    loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&raw);
                        if let Some(he) = text.find("\r\n\r\n") {
                            let want: usize = text[..he]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .and_then(|v| v.trim().parse().ok())
                                })
                                .unwrap_or(0);
                            if raw.len() >= he + 4 + want {
                                break;
                            }
                        }
                    }
                    let req = String::from_utf8_lossy(&raw);
                    let first = req.lines().next().unwrap_or("");
                    let resp = if first.starts_with("GET /precInfoP.do") {
                        format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{nts_addr}/qt/USEQTA002P.do?ntstDcmId=990001\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                    } else {
                        let body = serde_json::json!({
                            "status": "SUCCESS",
                            "data": {
                                "ASIQTB002PR01": {
                                    "dcmDVO": {
                                        "ntstDcmId": "990001",
                                        "ntstDcmTtl": "모의 국세 판례",
                                        "ntstDcmDscmCntn": "2025두2",
                                        "ntstDcmRgtDt": "2025.01.02",
                                        "frsRgtDtm": "20250102",
                                        "ntstDcmClCd": "09",
                                        "ntstDcmDcsClCd": "10",
                                        "ntstDcmGistCntn": "요지",
                                        "ntstDcmRplyCntn": "회답"
                                    },
                                    "dcmHwpEditorDVOList": [
                                        {"dcmFleTy": "html", "dcmFleByte": "<p>상세 본문</p>"}
                                    ],
                                    "dcmRltnStttList": []
                                }
                            }
                        })
                        .to_string();
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let tmp = std::env::temp_dir().join(format!("klaw_103_nb3_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let spec = find_target("prec").unwrap();
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(200.0));
        let shutdown = Arc::new(AtomicBool::new(false));

        // 음성 대조(INV-10): limit=0 무제한 수집은 페이지 횡단 동일 중복(unallowable=1)을 거부한다.
        let unlim_snap = tmp.join("snap_unlim");
        std::fs::create_dir_all(&unlim_snap).unwrap();
        let unlim_cfg = fetch_cfg(drf_base.clone(), unlim_snap.clone());
        let unlim_status = Arc::new(StatusStore::new(&unlim_snap));
        let err = run_target(&client, &limiter, &unlim_status, &unlim_cfg, spec, &shutdown)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("unique mismatch"), "{err}");
        assert!(err.contains("1 unallowable duplicates"), "{err}");
        assert!(err.contains("1 identical same-page duplicates"), "{err}");
        assert!(err.contains("first unallowable: 99 at page 2 position 1"), "{err}");
        assert!(!unlim_snap.join("prec/catalog.jsonl").exists());

        // 양성: limit=101 제한 수집(2페이지 수집)에서 일반 본문 100건 완료 직후 중간 body status
        // (fetched_now=100)가 기록된 채 NTS 본문이 대기 중일 때도 중복 필드가 그대로 유지되어야 한다.
        let mut cfg = fetch_cfg(drf_base, tmp.join("snap"));
        cfg.limit = 101;
        cfg.rps = 200.0;
        cfg.workers = 4;
        cfg.include_nts = true;
        cfg.nts_endpoints = NtsEndpointConfig {
            action_url: format!("http://{nts_addr}/action.do"),
            law_prec_url: format!("http://{nts_addr}/precInfoP.do"),
        };
        std::fs::create_dir_all(&cfg.snapshot).unwrap();
        let status_path = cfg.snapshot.join("status.json");
        let status = Arc::new(StatusStore::new(&cfg.snapshot));

        let observe_mid = async {
            let mut seen = None;
            // 100건을 20 rps 상한(5초)으로 받으므로 여유 있게 기다린다.
            for _ in 0..4000 {
                if let Ok(raw) = std::fs::read(&status_path) {
                    if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&raw) {
                        if v["prec"]["phase"] == "body" && v["prec"]["fetched_now"] == 100 {
                            seen = Some(v);
                            break;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            seen.expect("완료 직후 중간 body status 가 기록되지 않았다")
        };

        let (res, mid_st) = tokio::join!(
            run_target(&client, &limiter, &status, &cfg, spec, &shutdown),
            async {
                let st = observe_mid.await;
                nts_gate.add_permits(8);
                st
            }
        );
        res.unwrap();
        assert_eq!(mid_st["prec"]["phase"], "body");
        assert_eq!(mid_st["prec"]["fetched_now"], 100);
        assert_eq!(mid_st["prec"]["list_identical_same_page_duplicates"], 1);
        assert_eq!(
            mid_st["prec"]["list_identical_same_page_duplicate_serials"],
            serde_json::json!(["1"])
        );
        assert_eq!(
            mid_st["prec"]["list_identical_same_page_duplicate_serials_truncated"],
            false
        );
        assert_eq!(mid_st["prec"]["list_identical_adjacent_duplicates"], 1);
        assert_eq!(
            mid_st["prec"]["list_identical_adjacent_duplicate_serials"],
            serde_json::json!(["1"])
        );
        assert_eq!(mid_st["prec"]["list_metadata_differing_duplicates"], 0);
        assert_eq!(
            mid_st["prec"]["list_metadata_differing_duplicate_fields"],
            serde_json::json!([])
        );
        assert_eq!(mid_st["prec"]["list_unallowable_duplicates"], 1);

        let final_st: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&status_path).unwrap()).unwrap();
        assert_eq!(final_st["prec"]["phase"], "done");
        assert_eq!(final_st["prec"]["list_identical_same_page_duplicates"], 1);
        assert_eq!(
            final_st["prec"]["list_identical_same_page_duplicate_serials"],
            serde_json::json!(["1"])
        );
        assert_eq!(
            final_st["prec"]["list_identical_same_page_duplicate_serials_truncated"],
            false
        );
        assert_eq!(final_st["prec"]["list_identical_adjacent_duplicates"], 1);
        assert_eq!(
            final_st["prec"]["list_identical_adjacent_duplicate_serials"],
            serde_json::json!(["1"])
        );
        assert_eq!(final_st["prec"]["list_metadata_differing_duplicates"], 0);
        assert_eq!(final_st["prec"]["list_unallowable_duplicates"], 1);

        drf_srv.abort();
        nts_srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn shutdown_stops_with_error_and_leaves_no_partial_catalog() {
        let tmp = std::env::temp_dir().join(format!("klaw_767_shutdown_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(snap.join("law/list")).unwrap();
        std::fs::write(snap.join("law/list/page_00001.xml"), law_page(2, &[1, 2])).unwrap();

        let cfg = fetch_cfg("http://127.0.0.1:1/unused".into(), snap.clone());
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(20.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(true));

        let err = run_target(&client, &limiter, &status, &cfg, find_target("law").unwrap(), &shutdown)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("interrupted"), "{err}");
        assert!(
            !snap.join("law/catalog.jsonl").exists(),
            "partial catalog must not be written on shutdown"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn nts_limit_truncation_is_reported_incomplete() {
        let (base, srv) = spawn_mock_nts_server(false).await;
        let tmp = std::env::temp_dir().join(format!("klaw_767_ntslimit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(snap.join("prec/list")).unwrap();
        let prec_list = r#"<?xml version="1.0" encoding="UTF-8"?><PrecSearch><totalCnt>2</totalCnt><prec><판례일련번호>1001</판례일련번호><사건명>A</사건명><사건번호>1</사건번호><선고일자>20250101</선고일자><데이터출처명>국세법령정보시스템</데이터출처명><사건종류명>일반행정</사건종류명><사건종류코드>400107</사건종류코드></prec><prec><판례일련번호>1002</판례일련번호><사건명>B</사건명><사건번호>2</사건번호><선고일자>20250102</선고일자><데이터출처명>국세법령정보시스템</데이터출처명><사건종류명>일반행정</사건종류명><사건종류코드>400107</사건종류코드></prec></PrecSearch>"#;
        std::fs::write(snap.join("prec/list/page_00001.xml"), prec_list).unwrap();

        let mut cfg = fetch_cfg("http://127.0.0.1:1/unused".into(), snap.clone());
        cfg.include_nts = true;
        cfg.nts_limit = 1;
        cfg.nts_endpoints = NtsEndpointConfig {
            action_url: format!("{base}/action.do"),
            law_prec_url: format!("{base}/precInfoP.do"),
        };
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(20.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));

        let err = run_target(&client, &limiter, &status, &cfg, find_target("prec").unwrap(), &shutdown)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("nts_truncated=1"), "{err}");
        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap.join("status.json")).unwrap()).unwrap();
        assert_eq!(st["prec"]["phase"], "incomplete");
        assert_eq!(st["prec"]["nts_truncated"], 1);
        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// NTS 신원 불일치가 과거에도 같았으면 run_nts_batch 가 failed 대신
    /// route=nts 명시 unavailable 로 기록하고 본문은 쓰지 않는다 (#14).
    /// 과거 증거가 없으면 failed/incomplete 로 남는다(음성 대조).
    #[tokio::test]
    async fn nts_identity_mismatch_with_prior_evidence_becomes_unavailable() {
        let (base, srv) = spawn_mock_nts_server_mode(false, true).await;
        let prec_list = r#"<?xml version="1.0" encoding="UTF-8"?><PrecSearch><totalCnt>1</totalCnt><prec><판례일련번호>1002</판례일련번호><사건명>B</사건명><사건번호>2</사건번호><선고일자>20250102</선고일자><데이터출처명>국세법령정보시스템</데이터출처명><사건종류명>일반행정</사건종류명><사건종류코드>400107</사건종류코드></prec></PrecSearch>"#;
        let prior_error =
            "IDENTITY_MISMATCH: nts identity mismatch: expected ntstDcmId 990001, got 990002";
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(20.0));
        let shutdown = Arc::new(AtomicBool::new(false));

        // 양성: 같은 신원 불일치 반복 증거가 있으면 unavailable 로 분류돼 done.
        let tmp = std::env::temp_dir().join(format!("klaw_nts_ident_unavail_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(snap.join("prec/list")).unwrap();
        std::fs::write(snap.join("prec/list/page_00001.xml"), prec_list).unwrap();
        std::fs::write(
            snap.join("prec/failed.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({"serial": "1002", "name": "B", "error": prior_error})
            ),
        )
        .unwrap();
        let mut cfg = fetch_cfg("http://127.0.0.1:1/unused".into(), snap.clone());
        cfg.include_nts = true;
        cfg.nts_endpoints = NtsEndpointConfig {
            action_url: format!("{base}/action.do"),
            law_prec_url: format!("{base}/precInfoP.do"),
        };
        let status = Arc::new(StatusStore::new(&snap));
        run_target(&client, &limiter, &status, &cfg, find_target("prec").unwrap(), &shutdown)
            .await
            .unwrap();
        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap.join("status.json")).unwrap())
                .unwrap();
        assert_eq!(st["prec"]["phase"], "done", "{}", st["prec"]);
        assert_eq!(st["prec"]["unavailable"], 1, "{}", st["prec"]);
        assert_eq!(st["prec"]["failed"], 0, "{}", st["prec"]);
        assert_eq!(
            st["prec"]["unavailable_items"][0]["category"], "nts_identity_mismatch",
            "{}", st["prec"]
        );
        assert!(!snap.join("prec/body/1002.xml").exists(), "신원 다른 본문 저장 금지");
        let unavail = std::fs::read_to_string(snap.join("prec/unavailable.jsonl")).unwrap();
        let rec: serde_json::Value =
            serde_json::from_str(unavail.lines().next().unwrap()).unwrap();
        assert_eq!(rec["route"], "nts");
        assert_eq!(rec["category"], "nts_identity_mismatch");

        // 음성: 과거 증거가 없으면 같은 불일치도 failed/incomplete 로 남는다.
        let tmp2 = std::env::temp_dir().join(format!("klaw_nts_ident_failed_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp2);
        let snap2 = tmp2.join("snap");
        std::fs::create_dir_all(snap2.join("prec/list")).unwrap();
        std::fs::write(snap2.join("prec/list/page_00001.xml"), prec_list).unwrap();
        let mut cfg2 = fetch_cfg("http://127.0.0.1:1/unused".into(), snap2.clone());
        cfg2.include_nts = true;
        cfg2.nts_endpoints = NtsEndpointConfig {
            action_url: format!("{base}/action.do"),
            law_prec_url: format!("{base}/precInfoP.do"),
        };
        let status2 = Arc::new(StatusStore::new(&snap2));
        let err = run_target(
            &client,
            &limiter,
            &status2,
            &cfg2,
            find_target("prec").unwrap(),
            &shutdown,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("incomplete"), "{err}");
        let st2: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap2.join("status.json")).unwrap())
                .unwrap();
        assert_eq!(st2["prec"]["phase"], "incomplete", "{}", st2["prec"]);
        assert_eq!(st2["prec"]["failed"], 1, "{}", st2["prec"]);
        assert!(!snap2.join("prec/body/1002.xml").exists());

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_dir_all(&tmp2);
    }

    /// 결정적 unavailable 분류가 연속 실패 스트릭을 리셋하지 않는다 (#14).
    /// 실패-결정적-실패 순서에서 회로 차단(max=2)이 걸려 네 번째 항목은
    /// 처리되지 않아야 한다. 리셋하면 네 번째까지 실패로 기록된다.
    #[tokio::test]
    async fn nts_deterministic_unavailable_does_not_reset_consecutive_fails() {
        let (base, srv) = spawn_mock_nts_server_mode(false, true).await;
        let tmp = std::env::temp_dir().join(format!("klaw_nts_consec_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(snap.join("prec/list")).unwrap();
        let mut prec_list = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><PrecSearch><totalCnt>4</totalCnt>"#,
        );
        for serial in [1001, 1002, 1003, 1004] {
            prec_list.push_str(&format!(
                "<prec><판례일련번호>{serial}</판례일련번호><사건명>B{serial}</사건명><사건번호>{serial}</사건번호><선고일자>20250102</선고일자><데이터출처명>국세법령정보시스템</데이터출처명><사건종류명>일반행정</사건종류명><사건종류코드>400107</사건종류코드></prec>"
            ));
        }
        prec_list.push_str("</PrecSearch>");
        std::fs::write(snap.join("prec/list/page_00001.xml"), prec_list).unwrap();
        // 1002 만 과거 증거가 있어 결정적 unavailable 이 된다.
        std::fs::write(
            snap.join("prec/failed.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({"serial": "1002", "name": "B1002", "error": "IDENTITY_MISMATCH: nts identity mismatch: expected ntstDcmId 990001, got 990002"})
            ),
        )
        .unwrap();
        let mut cfg = fetch_cfg("http://127.0.0.1:1/unused".into(), snap.clone());
        cfg.include_nts = true;
        cfg.nts_workers = 1;
        cfg.nts_max_consecutive_fails = 2;
        cfg.nts_endpoints = NtsEndpointConfig {
            action_url: format!("{base}/action.do"),
            law_prec_url: format!("{base}/precInfoP.do"),
        };
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(20.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));
        let err = run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("prec").unwrap(),
            &shutdown,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("incomplete"), "{err}");
        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap.join("status.json")).unwrap())
                .unwrap();
        assert_eq!(st["prec"]["unavailable"], 1, "{}", st["prec"]);
        assert_eq!(
            st["prec"]["failed"], 2,
            "스트릭이 유지돼 1004 처리 전에 차단돼야 한다: {}",
            st["prec"]
        );
        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn unavailable_records_are_scoped_by_route_and_eff() {
        let (base, srv) = spawn_mock_nts_server(false).await;
        let tmp = std::env::temp_dir().join(format!("klaw_767_unavail_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(snap.join("prec/list")).unwrap();
        let prec_list = r#"<?xml version="1.0" encoding="UTF-8"?><PrecSearch><totalCnt>2</totalCnt><prec><판례일련번호>1001</판례일련번호><사건명>A</사건명><사건번호>1</사건번호><선고일자>20250101</선고일자><데이터출처명>국세법령정보시스템</데이터출처명><사건종류명>일반행정</사건종류명><사건종류코드>400107</사건종류코드></prec><prec><판례일련번호>1002</판례일련번호><사건명>B</사건명><사건번호>2</사건번호><선고일자>20250102</선고일자><데이터출처명>국세법령정보시스템</데이터출처명><사건종류명>일반행정</사건종류명><사건종류코드>400107</사건종류코드></prec></PrecSearch>"#;
        std::fs::write(snap.join("prec/list/page_00001.xml"), prec_list).unwrap();
        // 예전 실행이 남긴 unavailable 기록(라우팅 정보 없음 = 법령 API 경로). NTS 라우팅을 막지 않아야 한다 (#767).
        std::fs::write(
            snap.join("prec/unavailable.jsonl"),
            "{\"serial\":\"1001\",\"name\":\"A\",\"reason\":\"old\"}\n{\"serial\":\"1002\",\"name\":\"B\",\"reason\":\"old\"}\n",
        )
        .unwrap();

        let mut cfg = fetch_cfg("http://127.0.0.1:1/unused".into(), snap.clone());
        cfg.include_nts = true;
        cfg.nts_endpoints = NtsEndpointConfig {
            action_url: format!("{base}/action.do"),
            law_prec_url: format!("{base}/precInfoP.do"),
        };
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(20.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));

        run_target(&client, &limiter, &status, &cfg, find_target("prec").unwrap(), &shutdown)
            .await
            .unwrap();
        let manifest = std::fs::read_to_string(snap.join("prec/manifest.jsonl")).unwrap();
        assert_eq!(manifest.lines().count(), 2, "legacy unavailable must not block NTS route");
        srv.abort();

        // 라우팅이 같은 기록은 그대로 건너뛴다. 시행일이 다르면 다시 시도한다 (#767).
        let tmp2 = std::env::temp_dir().join(format!("klaw_767_unavail2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp2);
        let snap2 = tmp2.join("snap");
        std::fs::create_dir_all(snap2.join("law/list")).unwrap();
        std::fs::write(snap2.join("law/list/page_00001.xml"), law_page(2, &[1, 2])).unwrap();
        std::fs::write(
            snap2.join("law/unavailable.jsonl"),
            "{\"serial\":\"1\",\"name\":\"법1\",\"reason\":\"old\",\"eff\":\"20260101\",\"route\":\"law\"}\n{\"serial\":\"2\",\"name\":\"법2\",\"reason\":\"old\",\"eff\":\"20200101\",\"route\":\"law\"}\n",
        )
        .unwrap();
        let cfg2 = fetch_cfg("http://127.0.0.1:1/unused".into(), snap2.clone());
        let status2 = Arc::new(StatusStore::new(&snap2));
        let err = run_target(&client, &limiter, &status2, &cfg2, find_target("law").unwrap(), &shutdown)
            .await
            .unwrap_err();
        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap2.join("status.json")).unwrap())
                .unwrap();
        // 1번은 unavailable 로 건너뛰고, 2번은 시행일이 달라 다시 시도해 실패한다.
        assert_eq!(st["law"]["unavailable"], 1, "{st}");
        assert!(st["law"]["failed"].as_u64().unwrap_or(0) >= 1, "{st}");
        assert!(err.to_string().contains("incomplete"), "{err}");

        // 3) 이미 route="nts" 로 unavailable 에 들어간 항목도 나중에 --nts-staging 이 주어지면 복구되어야 한다 (#767).
        let tmp3 = std::env::temp_dir().join(format!("klaw_767_unavail3_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp3);
        let snap3 = tmp3.join("snap");
        let staging3 = tmp3.join("staging");
        std::fs::create_dir_all(snap3.join("prec/list")).unwrap();
        std::fs::create_dir_all(staging3.join("prec/body")).unwrap();
        let one_nts_prec = r#"<?xml version="1.0" encoding="UTF-8"?><PrecSearch><totalCnt>1</totalCnt><prec><판례일련번호>1001</판례일련번호><사건명>A</사건명><사건번호>1</사건번호><선고일자>20250101</선고일자><데이터출처명>국세법령정보시스템</데이터출처명></prec></PrecSearch>"#;
        std::fs::write(snap3.join("prec/list/page_00001.xml"), one_nts_prec).unwrap();
        std::fs::write(
            snap3.join("prec/unavailable.jsonl"),
            "{\"serial\":\"1001\",\"name\":\"A\",\"reason\":\"empty NTS content\",\"eff\":\"20250101\",\"route\":\"nts\"}\n",
        )
        .unwrap();
        let staged_xml = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>1001</판례정보일련번호><사건명><![CDATA[A]]></사건명><판례내용><![CDATA[스테이징으로 보충한 국세 판례 본문입니다. 200바이트 이상을 맞추기 위한 충분한 길이의 텍스트를 포함합니다. 012345678901234567890123456789]]></판례내용></PrecService>"#;
        std::fs::write(staging3.join("prec/body/1001.xml"), staged_xml).unwrap();
        let mut cfg3 = fetch_cfg("http://127.0.0.1:1/unused".into(), snap3.clone());
        cfg3.include_nts = true;
        cfg3.nts_staging = Some(staging3);
        let status3 = Arc::new(StatusStore::new(&snap3));
        run_target(&client, &limiter, &status3, &cfg3, find_target("prec").unwrap(), &shutdown)
            .await
            .unwrap();
        let man3 = std::fs::read_to_string(snap3.join("prec/manifest.jsonl")).unwrap();
        assert_eq!(man3.lines().count(), 1, "staged NTS XML must override prior nts unavailable");

        // 4) 본문 날짜 태그가 없는 타깃(elaw)도 --reuse-from 과 같은 스냅샷 이어받기에서 eff 가 같으면 재사용하고 바뀌면 다시 받는다 (#767).
        let tmp4 = std::env::temp_dir().join(format!("klaw_767_elaw_reuse_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp4);
        let prev4 = tmp4.join("prev");
        let snap4 = tmp4.join("snap");
        std::fs::create_dir_all(prev4.join("elaw/body")).unwrap();
        std::fs::create_dir_all(snap4.join("elaw/list")).unwrap();
        let elaw_list = r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><target>elaw</target><totalCnt>1</totalCnt><law><법령일련번호>102331</법령일련번호><법령ID>003112</법령ID><법령명영문>TEST ACT</법령명영문><법령구분명>법률</법령구분명><시행일자>20260101</시행일자></law></LawSearch>"#;
        std::fs::write(snap4.join("elaw/list/page_00001.xml"), elaw_list).unwrap();
        std::fs::write(
            prev4.join("elaw/catalog.jsonl"),
            "{\"serial\":\"102331\",\"law_id\":\"003112\",\"name\":\"TEST ACT\",\"kind\":\"법률\",\"eff\":\"20260101\"}\n",
        )
        .unwrap();
        let elaw_body = r#"<?xml version="1.0" encoding="utf-8"?><Law><InfSection><lsId>003112</lsId><lsNmEng>TEST ACT</lsNmEng></InfSection><JoSection><Jo No="1"><joCts>Article 1</joCts></Jo></JoSection></Law>"#;
        std::fs::write(prev4.join("elaw/body/102331.xml"), elaw_body).unwrap();
        let mut cfg4 = fetch_cfg("http://127.0.0.1:1/unused".into(), snap4.clone());
        cfg4.reuse_from = Some(prev4);
        let status4 = Arc::new(StatusStore::new(&snap4));
        run_target(&client, &limiter, &status4, &cfg4, find_target("elaw").unwrap(), &shutdown)
            .await
            .unwrap();
        let st4: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap4.join("status.json")).unwrap()).unwrap();
        assert_eq!(st4["elaw"]["reused_prev"], 1, "{st4}");

        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_dir_all(&tmp2);
        let _ = std::fs::remove_dir_all(&tmp3);
        let _ = std::fs::remove_dir_all(&tmp4);
    }

    #[tokio::test]
    async fn status_store_rejects_corrupt_file_and_preserves_other_targets() {
        let tmp = std::env::temp_dir().join(format!("klaw_767_status_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let status = StatusStore::new(&tmp);

        std::fs::write(tmp.join("status.json"), b"not json at all").unwrap();
        let err = status
            .update("law", serde_json::json!({"phase": "done"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("corrupt"), "{err}");
        assert_eq!(
            std::fs::read_to_string(tmp.join("status.json")).unwrap(),
            "not json at all"
        );

        std::fs::write(tmp.join("status.json"), br#"{"admrul":{"phase":"done"}}"#).unwrap();
        status
            .update("law", serde_json::json!({"phase": "list"}))
            .await
            .unwrap();
        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(tmp.join("status.json")).unwrap()).unwrap();
        assert_eq!(st["admrul"]["phase"], "done");
        assert_eq!(st["law"]["phase"], "list");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn derived_catalog_rejects_empty_key_conflicting_eff_and_bad_utf8() {
        let tmp = std::env::temp_dir().join(format!("klaw_767_derived_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("src")).unwrap();
        let ok = "{\"serial\":\"1\",\"law_id\":\"A1\",\"name\":\"가\",\"kind\":\"법률\",\"eff\":\"20260101\"}\n";
        std::fs::write(tmp.join("src/catalog.jsonl"), ok).unwrap();
        assert_eq!(
            load_derived_items(&tmp, "src", KeyField::LawId, 0).unwrap().len(),
            1
        );

        std::fs::write(
            tmp.join("src/catalog.jsonl"),
            "{\"serial\":\"1\",\"law_id\":\"\",\"name\":\"가\",\"kind\":\"\",\"eff\":\"\"}\n",
        )
        .unwrap();
        assert!(load_derived_items(&tmp, "src", KeyField::LawId, 0).is_err());

        std::fs::write(
            tmp.join("src/catalog.jsonl"),
            format!("{ok}{{\"serial\":\"2\",\"law_id\":\"A1\",\"name\":\"가\",\"kind\":\"법률\",\"eff\":\"20270101\"}}\n"),
        )
        .unwrap();
        assert!(load_derived_items(&tmp, "src", KeyField::LawId, 0).is_err());

        std::fs::write(tmp.join("src/catalog.jsonl"), b"{\"serial\":\"1\"}\n\xff\xfe\n").unwrap();
        assert!(load_derived_items(&tmp, "src", KeyField::Serial, 0).is_err());

        assert!(load_derived_items(&tmp, "missing", KeyField::Serial, 0).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn rejects_total_cnt_mismatch_empty_eff_reuse_auth_error_xml_and_identity_mismatch() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/DRF");
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path_q = req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("");
                    let parsed = Url::parse(&format!("http://localhost{path_q}")).unwrap();
                    let qp: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
                    let target = qp.get("target").map(String::as_str).unwrap_or("");
                    let page = qp.get("page").map(String::as_str).unwrap_or("1");
                    let id = qp.get("ID").or_else(|| qp.get("trmSeqs")).or_else(|| qp.get("MST")).map(String::as_str).unwrap_or("");

                    let body = if parsed.path() == "/DRF/lawSearch.do" && target == "law" {
                        // totalCnt=250 이지만 실제로는 2건만 반환 (#588-1)
                        if page == "1" {
                            r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>250</totalCnt><law><법령일련번호>1</법령일련번호><법령ID>000001</법령ID><법령명한글>가법</법령명한글><법령구분명>법률</법령구분명><시행일자>20260101</시행일자></law><law><법령일련번호>2</법령일련번호><법령ID>000002</법령ID><법령명한글>나법</법령명한글><법령구분명>법률</법령구분명><시행일자>20260101</시행일자></law></LawSearch>"#.to_string()
                        } else {
                            r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>250</totalCnt></LawSearch>"#.to_string()
                        }
                    } else if parsed.path() == "/DRF/lawSearch.do" && target == "lstrm" {
                        r#"<?xml version="1.0" encoding="UTF-8"?><LsTrmSearch><totalCnt>1</totalCnt><lstrm><법령용어ID>901</법령용어ID><법령용어명>선의</법령용어명><사전구분코드>01</사전구분코드></lstrm></LsTrmSearch>"#.to_string()
                    } else if parsed.path() == "/DRF/lawService.do" && target == "lstrm" && id == "901" {
                        r#"<?xml version="1.0" encoding="UTF-8"?><LsTrmService><법령용어ID>901</법령용어ID><법령용어명>선의</법령용어명><법령용어정의>새로 갱신된 정의이다.</법령용어정의></LsTrmService>"#.to_string()
                    } else if parsed.path() == "/DRF/lawSearch.do" && target == "prec" {
                        r#"<?xml version="1.0" encoding="UTF-8"?><PrecSearch><totalCnt>1</totalCnt><prec><판례일련번호>7001</판례일련번호><사건명>시험사건</사건명><사건번호>2025다100</사건번호><선고일자>20250601</선고일자></prec></PrecSearch>"#.to_string()
                    } else if parsed.path() == "/DRF/lawService.do" && target == "prec" && id == "7001" {
                        // 자식 요소를 가진 인증 오류 XML (#588-3)
                        r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><Result>FAIL</Result><Msg>사용자 정보 검증에 실패하였습니다.</Msg></PrecService>"#.to_string()
                    } else if parsed.path() == "/DRF/lawSearch.do" && target == "detc" {
                        r#"<?xml version="1.0" encoding="UTF-8"?><DetcSearch><totalCnt>1</totalCnt><Detc><헌재결정례일련번호>8001</헌재결정례일련번호><사건명>위헌심판</사건명><사건번호>2025헌마1</사건번호><종국일자>20250701</종국일자></Detc></DetcSearch>"#.to_string()
                    } else if parsed.path() == "/DRF/lawService.do" && target == "detc" && id == "8001" {
                        // 신원(일련번호 9999 != 8001)이 다른 본문 XML (#588-3)
                        r#"<?xml version="1.0" encoding="UTF-8"?><DetcService><헌재결정례일련번호>9999</헌재결정례일련번호><사건번호>2025헌마1</사건번호><종국일자>20250701</종국일자><결정요지>다른 결정문 본문이다.</결정요지></DetcService>"#.to_string()
                    } else {
                        String::new()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let tmp = std::env::temp_dir().join(format!("klaw_fetch_588_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let prev = tmp.join("prev");
        let snap = tmp.join("snap");
        std::fs::create_dir_all(prev.join("lstrm/body")).unwrap();
        std::fs::write(
            prev.join("lstrm/catalog.jsonl"),
            "{\"serial\":\"901\",\"law_id\":\"901\",\"name\":\"선의\",\"kind\":\"01\",\"eff\":\"\"}\n",
        )
        .unwrap();
        std::fs::write(
            prev.join("lstrm/body/901.xml"),
            r#"<?xml version="1.0" encoding="UTF-8"?><LsTrmService><법령용어ID>901</법령용어ID><법령용어명>선의</법령용어명><법령용어정의>구 스냅샷 정의이다.</법령용어정의></LsTrmService>"#,
        )
        .unwrap();

        let cfg = FetchConfig {
            oc: "DUMMY".into(),
            base_url: base,
            snapshot: snap.clone(),
            reuse_from: Some(prev),
            rps: 20.0,
            workers: 2,
            limit: 0,
            list_only_override: false,
            include_nts: false,
            nts_rps: 1.0,
            nts_workers: 1,
            nts_max_consecutive_fails: 5,
            nts_limit: 0,
            nts_staging: None,
            nts_endpoints: NtsEndpointConfig {
                action_url: "http://127.0.0.1:1/unused".into(),
                law_prec_url: "http://127.0.0.1:1/unused".into(),
            },
        };
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(20.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));

        // 1. totalCnt=250 vs 수집 2건은 에러 반환
        assert!(
            run_target(&client, &limiter, &status, &cfg, find_target("law").unwrap(), &shutdown)
                .await
                .is_err()
        );

        // 2. eff 가 빈 lstrm 은 구 스냅샷을 재사용하지 않고 최신 본문을 받아야 함
        run_target(&client, &limiter, &status, &cfg, find_target("lstrm").unwrap(), &shutdown)
            .await
            .unwrap();
        let lstrm_body = std::fs::read_to_string(snap.join("lstrm/body/901.xml")).unwrap();
        assert!(lstrm_body.contains("새로 갱신된 정의이다."));

        // 3. 자식 요소를 가진 인증 오류 XML 은 실패 처리(manifest 0, Err)되어야 함
        assert!(
            run_target(&client, &limiter, &status, &cfg, find_target("prec").unwrap(), &shutdown)
                .await
                .is_err()
        );
        let prec_man = std::fs::read_to_string(snap.join("prec/manifest.jsonl")).unwrap_or_default();
        assert_eq!(prec_man.lines().count(), 0);

        // 4. 본문 일련번호 불일치 XML 도 실패 처리되어야 함
        assert!(
            run_target(&client, &limiter, &status, &cfg, find_target("detc").unwrap(), &shutdown)
                .await
                .is_err()
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn item_915(serial: &str, eff: &str) -> CatalogItem {
        CatalogItem {
            serial: serial.to_string(),
            body_id: None,
            law_id: String::new(),
            name: "test".to_string(),
            kind: String::new(),
            eff: eff.to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        }
    }

    /// #915: 본문을 확보한 법령·시행일이 바뀐 옛 기록·카탈로그에서 빠진 법령의 unavailable 줄을
    /// 정리하고 같은 serial 중복을 하나로 접는다.
    #[test]
    fn issue_915_finalize_unavailable_keeps_only_still_missing_current_catalog() {
        let tmp = std::env::temp_dir().join(format!("klaw_fetch_915_unavail_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let body = tmp.join("body");
        std::fs::create_dir_all(&body).unwrap();
        std::fs::write(body.join("A.xml"), b"<Law/>").unwrap();
        // B 는 본문이 없다(아직 unavailable).
        let up = tmp.join("unavailable.jsonl");
        let lines = [
            r#"{"serial":"A","name":"a","reason":"x","eff":"20260101","route":"law"}"#,
            r#"{"serial":"B","name":"b","reason":"old","eff":"20250101","route":"law"}"#,
            r#"{"serial":"B","name":"b","reason":"new1","eff":"20260101","route":"law"}"#,
            r#"{"serial":"B","name":"b","reason":"new2","eff":"20260101","route":"law"}"#,
            r#"{"serial":"C","name":"c","reason":"x","eff":"20260101","route":"nts"}"#,
            r#"{"serial":"Z","name":"z","reason":"gone","eff":"20260101","route":"law"}"#,
        ];
        std::fs::write(&up, format!("{}\n", lines.join("\n"))).unwrap();
        let items = vec![item_915("A", "20260101"), item_915("B", "20260101"), item_915("C", "20260101")];
        let n = finalize_unavailable(&up, &items, &body, |_| ROUTE_LAW).unwrap();
        assert_eq!(n, 1, "남아야 하는 것은 B 하나뿐이다");
        let kept = std::fs::read_to_string(&up).unwrap();
        assert!(kept.contains(r#""serial":"B""#), "{kept}");
        assert!(kept.contains("new2"), "마지막 기록을 남겨야 한다: {kept}");
        assert!(!kept.contains(r#""serial":"A""#), "본문을 확보한 A 가 남음: {kept}");
        assert!(!kept.contains(r#""serial":"Z""#), "카탈로그에서 빠진 Z 가 남음: {kept}");
        assert!(!kept.contains("20250101"), "옛 시행일 기록이 남음: {kept}");
        assert!(!kept.contains(r#""serial":"C""#), "라우트가 바뀐 옛 기록이 남음: {kept}");
        assert_eq!(kept.lines().count(), 1, "중복 줄: {kept}");

        // 본문이 하나도 없고 카탈로그에서도 빠지면 파일을 비운다(빈 파일 대신 삭제).
        let items_a = vec![item_915("A", "20260101")];
        assert_eq!(finalize_unavailable(&up, &items_a, &body, |_| ROUTE_LAW).unwrap(), 0);
        assert!(!up.exists(), "남은 unavailable 기록이 없으면 파일을 지운다");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// #915: 카탈로그에서 빠진 serial 의 옛 본문 파일을 지운다.
    #[test]
    fn issue_915_prune_stale_bodies_removes_only_out_of_catalog() {
        let tmp = std::env::temp_dir().join(format!("klaw_fetch_915_prune_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        for s in ["A", "B", "Z"] {
            std::fs::write(tmp.join(format!("{s}.xml")), b"<Law/>").unwrap();
        }
        std::fs::write(tmp.join("notes.txt"), b"keep").unwrap();
        // 긴 복합 serial 의 해시 본문도 카탈로그에 있으면 지우지 않는다.
        let long_serial = vec!["5413257"; 60].join(",");
        let long_path = safe_body_path(&tmp, &long_serial).unwrap();
        std::fs::write(&long_path, b"<Law/>").unwrap();
        // 카탈로그 밖 stale 해시 본문은 삭제한다.
        let stale_serial = vec!["9999999"; 60].join(",");
        let stale_path = safe_body_path(&tmp, &stale_serial).unwrap();
        std::fs::write(&stale_path, b"<Law/>").unwrap();
        let items = vec![
            item_915("A", ""),
            item_915("B", ""),
            item_915(&long_serial, ""),
        ];
        assert_eq!(prune_stale_bodies(&tmp, &items).unwrap(), 2);
        assert!(!stale_path.exists(), "stale 해시 본문이 남음");
        assert!(tmp.join("A.xml").is_file() && tmp.join("B.xml").is_file());
        assert!(long_path.is_file(), "해시 본문이 정리 단계에서 삭제됐다");
        assert!(!tmp.join("Z.xml").exists(), "카탈로그에서 빠진 Z.xml 이 남음");
        assert!(tmp.join("notes.txt").is_file(), ".xml 이 아닌 파일은 건드리지 않는다");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// #911: 스냅샷 디렉터리 잠금 없이 두 수집 과정이 겹치면 status.json 의 다른 타깃 기록을
    /// 잃고, 본문 캐시 삭제가 방금 쓴 본문을 지운다. 파일 잠금이 갱신을 직렬화해야 한다.
    #[tokio::test]
    async fn status_store_serializes_concurrent_updates() {
        let tmp = std::env::temp_dir().join(format!("klaw_911_status_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(&snap).unwrap();
        let s1 = StatusStore::new(&snap);
        let s2 = StatusStore::new(&snap);
        let a = async {
            for i in 0..20 {
                s1.update(&format!("a{i}"), serde_json::json!({"phase": "body"})).await.unwrap();
            }
        };
        let b = async {
            for i in 0..20 {
                s2.update(&format!("b{i}"), serde_json::json!({"phase": "body"})).await.unwrap();
            }
        };
        tokio::join!(a, b);
        let txt = std::fs::read_to_string(snap.join("status.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&txt).unwrap();
        let obj = v.as_object().unwrap();
        assert_eq!(obj.len(), 40, "겹친 status 갱신이 서로를 덮어썼다");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn write_unavail_record_propagates_write_errors() {
        let tmp = std::env::temp_dir().join(format!("klaw_911_unavail_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let p = tmp.join("unavailable.jsonl");
        std::fs::write(&p, "").unwrap();
        let mut f = std::fs::File::open(&p).unwrap();
        let rec = UnavailRecord {
            serial: "1".into(),
            name: "x".into(),
            reason: "y".into(),
            category: String::new(),
            eff: "".into(),
            route: ROUTE_LAW,
        };
        assert!(write_unavail_record(&mut f, &rec).is_err(), "쓰기 오류를 성공으로 보면 안 된다");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn prior_one(serial: &str, error: &str) -> HashMap<String, Vec<String>> {
        let mut m = HashMap::new();
        m.insert(serial.to_string(), vec![error.to_string()]);
        m
    }

    /// #119: 결정적 상류 결함의 범주 분류와 (타깃×범주) 행렬, 반복 증거 조건 (INV-10).
    #[test]
    fn issue_119_deterministic_unavailable_matrix_and_prior_evidence() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "lsDelegated",
                "http_500",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 500 Internal Server Error",
            ),
            (
                "lsDelegated",
                "html",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: received HTML instead of API XML",
            ),
            (
                "thdCmp_deleg",
                "ill_formed_xml",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: XML parse error: Expecting </법률조문> found </위임조문삼단비교>",
            ),
            (
                "thdCmp_deleg",
                "http_500",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 500 Internal Server Error",
            ),
            (
                "thdCmp_cite",
                "html",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: received <html> root instead of API XML",
            ),
            (
                "eflaw_history",
                "ill_formed_xml",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: unclosed XML tag",
            ),
            (
                "eflaw_history",
                "http_500",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 500 Internal Server Error",
            ),
            (
                "ordin",
                "http_404",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 404 Not Found",
            ),
            (
                "lsStmd",
                "serial_drift",
                "body serial mismatch on <법령일련번호>: expected '290519', got '293987'",
            ),
        ];
        for (target, cat, err) in cases {
            let spec = find_target(target).unwrap();
            let prior = prior_one("290519", err);
            let (got_cat, reason) = deterministic_unavailable_reason(spec, "290519", err, &prior)
                .unwrap_or_else(|| panic!("{target}/{cat} 는 분류되어야 한다"));
            assert_eq!(got_cat, *cat, "{target}/{cat}");
            if *cat == "serial_drift" {
                assert!(
                    reason.starts_with(
                        "[unavailable_drift] catalog serial 290519 but body serial 293987"
                    ),
                    "{reason}"
                );
            } else {
                assert!(
                    reason.starts_with(&format!(
                        "[{cat}] deterministic upstream failure repeated from prior run:"
                    )),
                    "{reason}"
                );
            }
            // 음성: 과거 증거가 없으면 분류하지 않는다.
            assert!(
                deterministic_unavailable_reason(spec, "290519", err, &HashMap::new()).is_none(),
                "{target}/{cat}: 과거 증거 없음"
            );
            // 음성: 과거 범주가 다르면 분류하지 않는다.
            let other = if *cat == "http_500" {
                "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 404 Not Found"
            } else {
                "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 500 Internal Server Error"
            };
            assert!(
                deterministic_unavailable_reason(spec, "290519", err, &prior_one("290519", other))
                    .is_none(),
                "{target}/{cat}: 과거 범주 다름"
            );
            // 음성: 다른 serial 의 과거 기록은 증거가 아니다.
            assert!(
                deterministic_unavailable_reason(spec, "290519", err, &prior_one("111111", err))
                    .is_none(),
                "{target}/{cat}: 다른 serial 의 과거 기록"
            );
        }

        // 음성: 행렬 밖 (타깃×범주) 조합은 과거 같은 범주 기록이 있어도 분류하지 않는다.
        for (target, err) in [
            (
                "ordin",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 500 Internal Server Error",
            ),
            (
                "law",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 500 Internal Server Error",
            ),
            (
                "thdCmp_cite",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: XML parse error: boom",
            ),
            (
                "ordin",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: received HTML instead of API XML",
            ),
            (
                "lsStmd",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 500 Internal Server Error",
            ),
            (
                "eflaw_current",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: XML parse error: boom",
            ),
            (
                "baiPvcs",
                "failed after 6 attempts for https://example.test/DRF/lawService.do: XML parse error: boom",
            ),
        ] {
            let spec = find_target(target).unwrap();
            assert!(
                deterministic_unavailable_reason(spec, "290519", err, &prior_one("290519", err))
                    .is_none(),
                "{target}: 행렬 밖 조합은 분류하지 않는다: {err}"
            );
        }

        // 음성: serial_drift 는 과거와 got serial 까지 같아야 한다.
        let ls = find_target("lsStmd").unwrap();
        let now = "body serial mismatch on <법령일련번호>: expected '290519', got '293987'";
        let before_other = "body serial mismatch on <법령일련번호>: expected '290519', got '294000'";
        assert!(deterministic_unavailable_reason(ls, "290519", now, &prior_one("290519", before_other))
            .is_none());

        // 음성: 일시 오류(429/502/503/504·네트워크)와 날짜/종류 불일치·got 0 은 범주가 없다.
        for err in [
            "failed after 6 attempts for https://example.test: HTTP 429",
            "failed after 6 attempts for https://example.test: HTTP 502 Bad Gateway",
            "failed after 6 attempts for https://example.test: HTTP 503 Service Unavailable",
            "failed after 6 attempts for https://example.test: HTTP 504 Gateway Timeout",
            "error sending request for url (https://example.test): connection refused",
            "body date mismatch on <시행일자>: expected '20260101', got '20250101'",
            "body kind mismatch on <법종구분>: expected '법률', got '대통령령'",
            "body serial mismatch on <법령일련번호>: expected '290519', got '0'",
        ] {
            assert!(failure_category(err).is_none(), "범주 없음이어야 한다: {err}");
        }
        assert_eq!(failure_category(now), Some("serial_drift"));
        assert_eq!(failure_category("HTTP 500 Internal Server Error"), Some("http_500"));
        assert_eq!(failure_category("HTTP 404 Not Found"), Some("http_404"));
        assert_eq!(failure_category("received HTML instead of API XML"), Some("html"));
        assert_eq!(failure_category("XML parse error: x"), Some("ill_formed_xml"));
        assert_eq!(failure_category("unclosed XML tag"), Some("ill_formed_xml"));
        assert_eq!(failure_category("unexpected closing tag"), Some("ill_formed_xml"));
    }

    /// prec 잔여 분류 (#14): 동등성을 확정할 수 없는 사건번호 불일치 2건과
    /// NTS 신원 불일치 11건은 같은 실패가 반복될 때만 명시 unavailable 이 된다.
    #[test]
    fn prec_kind_and_nts_identity_mismatch_need_exact_repeat_evidence() {
        let prec = find_target("prec").unwrap();
        let kind_err = "body kind mismatch on <사건번호>: expected '92누1', got '92누3120'";
        let (cat, reason) =
            deterministic_unavailable_reason(prec, "203105", kind_err, &prior_one("203105", kind_err))
                .unwrap();
        assert_eq!(cat, "prec_kind_mismatch");
        assert!(reason.starts_with("[prec_kind_mismatch]"), "{reason}");
        // 과거 증거 없음·다른 불일치 쌍·다른 타깃은 분류하지 않는다.
        assert!(
            deterministic_unavailable_reason(prec, "203105", kind_err, &HashMap::new()).is_none()
        );
        let other_kind = "body kind mismatch on <사건번호>: expected '대법원', got '2008다72318'";
        assert!(deterministic_unavailable_reason(
            prec,
            "203105",
            kind_err,
            &prior_one("203105", other_kind)
        )
        .is_none());
        let detc = find_target("detc").unwrap();
        assert!(deterministic_unavailable_reason(
            detc,
            "203105",
            kind_err,
            &prior_one("203105", kind_err)
        )
        .is_none());

        let nts_err =
            "IDENTITY_MISMATCH: nts identity mismatch: expected ntstDcmId 200000000000024151, got missing";
        let (cat, reason) =
            deterministic_unavailable_reason(prec, "625429", nts_err, &prior_one("625429", nts_err))
                .unwrap();
        assert_eq!(cat, "nts_identity_mismatch");
        assert!(reason.starts_with("[nts_identity_mismatch]"), "{reason}");
        // 구 기록(got 없음)은 기대 신원 일치만으로 반복 증거가 된다.
        let legacy = "IDENTITY_MISMATCH: nts identity mismatch: expected ntstDcmId 200000000000024151";
        assert!(
            deterministic_unavailable_reason(prec, "625429", nts_err, &prior_one("625429", legacy))
                .is_some()
        );
        // 실제 신원이 바뀌거나 기대 신원이 다르면 분류하지 않는다.
        let other_got =
            "IDENTITY_MISMATCH: nts identity mismatch: expected ntstDcmId 200000000000024151, got 123";
        assert!(deterministic_unavailable_reason(
            prec,
            "625429",
            nts_err,
            &prior_one("625429", other_got)
        )
        .is_none());
        let other_expected =
            "IDENTITY_MISMATCH: nts identity mismatch: expected ntstDcmId 999, got missing";
        assert!(deterministic_unavailable_reason(
            prec,
            "625429",
            nts_err,
            &prior_one("625429", other_expected)
        )
        .is_none());
        assert!(
            deterministic_unavailable_reason(prec, "625429", nts_err, &HashMap::new()).is_none()
        );
        // 음성: 상류 텍스트에 생성 문구가 섞여도 범주로 분류하지 않는다 (#122 앵커).
        for spoof in [
            "API error message errMsg=body kind mismatch on <사건번호>: expected '92누1', got '92누3120'",
            "API error message errMsg=nts identity mismatch: expected ntstDcmId 1, got missing",
        ] {
            assert!(failure_category(spoof).is_none(), "부분문자열 오분류 금지: {spoof}");
        }
    }

    /// #122 (validNB 1): `failure_category` 는 상류 ApiError 메시지 본문의 임의 텍스트를
    /// 부분문자열로 훑지 않고, 이 코드가 생성한 정확한 문구·접두사에만 맞춘다 (INV-10).
    #[test]
    fn issue_122_failure_category_anchors_generated_phrases_only() {
        // 양성: 생성 문구(재시도 래퍼 뒤 포함)는 그대로 분류된다.
        let positive: &[(&str, &str)] = &[
            (
                "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 500 Internal Server Error",
                "http_500",
            ),
            ("HTTP 500 Internal Server Error", "http_500"),
            (
                "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 404 Not Found",
                "http_404",
            ),
            (
                "failed after 6 attempts for https://example.test/DRF/lawService.do: received HTML instead of API XML",
                "html",
            ),
            (
                "failed after 6 attempts for https://example.test/DRF/lawService.do: received <html> root instead of API XML",
                "html",
            ),
            (
                "failed after 6 attempts for https://example.test/DRF/lawService.do: XML parse error: Expecting </법률조문> found </위임조문삼단비교>",
                "ill_formed_xml",
            ),
            (
                "failed after 6 attempts for https://example.test/DRF/lawService.do: unclosed XML tag",
                "ill_formed_xml",
            ),
            (
                "failed after 6 attempts for https://example.test/DRF/lawService.do: unexpected closing tag",
                "ill_formed_xml",
            ),
            (
                "body serial mismatch on <법령일련번호>: expected '290519', got '293987'",
                "serial_drift",
            ),
        ];
        for (err, want) in positive {
            assert_eq!(failure_category(err), Some(*want), "양성 대조: {err}");
        }

        // 음성: 상류 ApiError 메시지에 생성 문구가 텍스트로 섞여도 분류하지 않는다.
        for err in [
            "API error XML root <Error>: HTTP 500 Internal Server Error",
            "API <Law> error payload: received HTML instead of API XML",
            "API error message errMsg=upstream says HTTP 500 and HTML <html>",
            "API error message resultMsg=XML parse error: boom",
            "API error message errMsg=body serial mismatch on <법령일련번호>: expected '290519', got '293987'",
            "failed after 6 attempts for https://example.test/DRF/lawService.do: connection refused: HTTP 500 HTML",
            "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 5000 not a status",
        ] {
            assert!(
                failure_category(err).is_none(),
                "음성 대조(부분문자열 오분류 금지): {err}"
            );
        }

        // 음성: 행렬 적중 타깃의 과거 기록이 있어도 상류 텍스트가 만든 범주는 unavailable 로
        // 분류되지 않는다. 양성 대조로 같은 타깃의 생성 문구는 분류된다.
        let ls_deleg = find_target("lsDelegated").unwrap();
        let spoof = "API error XML root <Error>: HTTP 500 Internal Server Error";
        assert!(
            deterministic_unavailable_reason(ls_deleg, "1", spoof, &prior_one("1", spoof)).is_none(),
            "상류 ApiError 텍스트는 반복 기록이 있어도 http_500 으로 분류하지 않는다"
        );
        let genuine = "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 500 Internal Server Error";
        assert_eq!(
            deterministic_unavailable_reason(ls_deleg, "1", genuine, &prior_one("1", genuine))
                .map(|(c, _)| c),
            Some("http_500"),
            "양성 대조: 생성 문구는 과거 기록과 함께 분류된다"
        );
    }

    /// #124 (validNB 1): `serial_drift` 도 다른 범주처럼 재시도 래퍼를 벗긴 마지막 시도
    /// 오류에서 판정한다. `failure_category` 와 `deterministic_unavailable_reason` 모두
    /// 래퍼 유무와 무관하게 같은 생성 문구를 같은 범주로 분류한다 (INV-10 양성/음성 대조).
    #[test]
    fn issue_124_serial_drift_matches_after_unwrapping_retry_wrapper() {
        let wrapped_serial = "failed after 6 attempts for https://example.test/DRF/lawService.do: body serial mismatch on <법령일련번호>: expected '290519', got '293987'";
        let bare_serial =
            "body serial mismatch on <법령일련번호>: expected '290519', got '293987'";

        // 양성: 래퍼가 붙은 생성 문구도 unwrapped 와 동일하게 serial_drift 로 분류된다.
        assert_eq!(failure_category(bare_serial), Some("serial_drift"));
        assert_eq!(
            failure_category(wrapped_serial),
            Some("serial_drift"),
            "양성 대조: 래퍼 뒤 serial 드리프트"
        );

        // 양성: 동일 serial 드리프트가 과거 기록과 함께 있으면 래퍼 형태에서도 unavailable 로 분류된다.
        let ls_stmd = find_target("lsStmd").unwrap();
        for (current, prior_err) in [
            (wrapped_serial, wrapped_serial),
            (wrapped_serial, bare_serial),
            (bare_serial, wrapped_serial),
        ] {
            let prior = prior_one("290519", prior_err);
            let (cat, reason) = deterministic_unavailable_reason(ls_stmd, "290519", current, &prior)
                .unwrap_or_else(|| panic!("양성 대조: current={current}, prior={prior_err}"));
            assert_eq!(cat, "serial_drift");
            assert!(
                reason
                    .starts_with("[unavailable_drift] catalog serial 290519 but body serial 293987"),
                "{reason}"
            );
        }

        // 음성: 상류 ApiError 텍스트 안에 생성 문구가 섞여 있거나 생성 문구 형태가 아니면 분류하지 않는다.
        for err in [
            "API error message errMsg=failed after 6 attempts for https://example.test/DRF/lawService.do: body serial mismatch on <법령일련번호>: expected '290519', got '293987'",
            "failed after 6 attempts for https://example.test/DRF/lawService.do: connection refused: body serial mismatch on <법령일련번호>: expected '290519', got '293987'",
            "failed after 6 attempts for https://example.test/DRF/lawService.do: body serial mismatch on <법령일련번호>: expected '290519', got '0'",
            "failed after 6 attempts for https://example.test/DRF/lawService.do: body serial mismatch on <법령일련번호>: expected '290519', got '293987' trailing",
        ] {
            assert!(failure_category(err).is_none(), "음성 대조: {err}");
        }

        // 음성: 래퍼 형태라도 got serial 이 과거 기록과 다르면 unavailable 로 분류하지 않는다.
        let different_got = "failed after 6 attempts for https://example.test/DRF/lawService.do: body serial mismatch on <법령일련번호>: expected '290519', got '111111'";
        let prior = prior_one("290519", wrapped_serial);
        assert!(
            deterministic_unavailable_reason(ls_stmd, "290519", different_got, &prior).is_none(),
            "음성 대조: 다른 got serial"
        );
        // 음성: 과거 기록이 다른 범주(HTTP 500)이면 serial_drift 로 반복 분류하지 않는다.
        let prior_500 = prior_one(
            "290519",
            "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 500 Internal Server Error",
        );
        assert!(
            deterministic_unavailable_reason(ls_stmd, "290519", wrapped_serial, &prior_500)
                .is_none(),
            "음성 대조: 과거 범주 불일치"
        );
    }

    /// #130 (validNB 1): 재시도 래퍼가 이중·다중으로 중첩되어도 생성 래퍼 문법(`N > 0` ASCII 숫자,
    /// 공백 없는 `http(s)://<host>` URL, 비어 있지 않은 내부 오류)을 만족하는 바깥 계층만
    /// 결정론적으로 벗겨 마지막 시도 오류를 복원하고, 위조·비래퍼 문맥은 그대로 보존한다 (INV-10).
    #[test]
    fn issue_130_last_attempt_error_unwraps_nested_retry_wrappers_deterministically() {
        let bare_drift =
            "body serial mismatch on <법령일련번호>: expected '290519', got '293987'";
        let single_drift = format!(
            "failed after 6 attempts for https://example.test/DRF/lawService.do: {bare_drift}"
        );
        let double_drift = format!(
            "failed after 2 attempts for http://example.test/proxy/lawService.do: {single_drift}"
        );
        let triple_500 = "failed after 4 attempts for https://example.test/outer: failed after 3 attempts for http://example.test/mid: failed after 6 attempts for https://example.test/inner: HTTP 500 Internal Server Error";

        // 양성: 이중·삼중 래퍼 모두 마지막 시도 오류까지 정확히 벗겨지고 범주·반복 판정이 일치한다.
        assert_eq!(last_attempt_error(&double_drift), bare_drift);
        assert_eq!(last_attempt_error(triple_500), "HTTP 500 Internal Server Error");
        assert_eq!(failure_category(&double_drift), Some("serial_drift"));
        assert_eq!(failure_category(triple_500), Some("http_500"));

        let double_404 = "failed after 2 attempts for https://example.test:8443/outer: failed after 6 attempts for http://[::1]:18080/inner: HTTP 404 Not Found";
        let double_html = "failed after 2 attempts for https://***@example.test:8443/outer: failed after 6 attempts for http://[::1]/inner: received HTML instead of API XML";
        let double_xml = "failed after 2 attempts for https://example.test?OC=***: failed after 6 attempts for https://example.test#frag: unclosed XML tag";
        assert_eq!(failure_category(double_404), Some("http_404"));
        assert_eq!(failure_category(double_html), Some("html"));
        assert_eq!(failure_category(double_xml), Some("ill_formed_xml"));

        let ls_stmd = find_target("lsStmd").unwrap();
        for (current, prior_err) in [
            (double_drift.as_str(), single_drift.as_str()),
            (single_drift.as_str(), double_drift.as_str()),
            (double_drift.as_str(), bare_drift),
            (bare_drift, double_drift.as_str()),
        ] {
            let prior = prior_one("290519", prior_err);
            let (cat, _) = deterministic_unavailable_reason(ls_stmd, "290519", current, &prior)
                .unwrap_or_else(|| panic!("양성 대조(다중 래퍼 교차 반복): current={current}"));
            assert_eq!(cat, "serial_drift");
        }

        // 음성 1: 바깥 1겹 뒤에 상류 ApiError·네트워크 문구가 끼어든 내부 가짜 래퍼는 벗기지 않는다.
        for embedded_spoof in [
            format!("failed after 6 attempts for https://example.test/a: API error message errMsg={single_drift}"),
            format!("failed after 6 attempts for https://example.test/a: connection refused: {single_drift}"),
            "failed after 6 attempts for https://example.test/a: API <Error>: failed after 6 attempts for https://example.test/b: HTTP 500 Internal Server Error".to_string(),
        ] {
            assert!(
                failure_category(&embedded_spoof).is_none(),
                "음성 대조(중간 비래퍼 문맥 투과 금지): {embedded_spoof}"
            );
            let prior = prior_one("290519", &single_drift);
            assert!(
                deterministic_unavailable_reason(ls_stmd, "290519", &embedded_spoof, &prior)
                    .is_none(),
                "음성 대조(중간 비래퍼 unavailable 오승격 금지): {embedded_spoof}"
            );
        }

        // 음성 2: attempts(양의 ASCII 정수) 또는 URL(공백 없는 http/https + 비어 있지 않은 호스트) 위반은 거부한다.
        for malformed in [
            "failed after  attempts for https://example.test/a: HTTP 500 Internal Server Error",
            "failed after 0 attempts for https://example.test/a: HTTP 500 Internal Server Error",
            "failed after 00 attempts for https://example.test/a: HTTP 500 Internal Server Error",
            "failed after six attempts for https://example.test/a: HTTP 500 Internal Server Error",
            "failed after 6x attempts for https://example.test/a: HTTP 500 Internal Server Error",
            "failed after 6 attempts for upstream-service: HTTP 500 Internal Server Error",
            "failed after 6 attempts for ftp://example.test/a: HTTP 500 Internal Server Error",
            "failed after 6 attempts for http://: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https://: HTTP 500 Internal Server Error",
            "failed after 6 attempts for http:///DRF/lawService.do: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https:///a: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https://?x=1: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https://#frag: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https://:8443/a: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https://example.test:/a: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https://example.test:bad/a: HTTP 500 Internal Server Error",
            "failed after 6 attempts for http://[]/a: HTTP 500 Internal Server Error",
            "failed after 6 attempts for http://[::1/a: HTTP 500 Internal Server Error",
            "failed after 6 attempts for http://[::1]extra/a: HTTP 500 Internal Server Error",
            "failed after 6 attempts for http://[::1]:/a: HTTP 500 Internal Server Error",
            "failed after 6 attempts for http://[::1]:bad/a: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https://@example.test/a: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https://***@/a: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https://example.test/a spoof: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https://example.test/a\tspoof: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https://example.test/a\nspoof: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https://example.test/a\x0Bspoof: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https://example.test/a\x0Cspoof: HTTP 500 Internal Server Error",
            "failed after 6 attempts for https://example.test/a\rspoof: HTTP 500 Internal Server Error",
        ] {
            assert_eq!(
                last_attempt_error(malformed),
                malformed,
                "음성 대조(위조 래퍼 불변 유지): {malformed}"
            );
            assert!(
                failure_category(malformed).is_none(),
                "음성 대조(위조 래퍼 범주 분류 금지): {malformed}"
            );
        }

        // 음성 2b: 바깥 계층은 유효하지만 안쪽 계층의 호스트 세그먼트가 비어 있으면(`https:///...`)
        //          안쪽 위조 래퍼에서 즉시 멈추고 범주 분류를 거부한다 (#133 validNB-1).
        let nested_empty_host = "failed after 6 attempts for https://example.test/outer: failed after 3 attempts for https:///inner: HTTP 500 Internal Server Error";
        assert_eq!(
            last_attempt_error(nested_empty_host),
            "failed after 3 attempts for https:///inner: HTTP 500 Internal Server Error"
        );
        assert!(failure_category(nested_empty_host).is_none());

        let nested_vt_url = "failed after 6 attempts for https://example.test/outer: failed after 3 attempts for https://example.test/inner\x0Bspoof: HTTP 500 Internal Server Error";
        assert_eq!(
            last_attempt_error(nested_vt_url),
            "failed after 3 attempts for https://example.test/inner\x0Bspoof: HTTP 500 Internal Server Error"
        );
        assert!(failure_category(nested_vt_url).is_none());

        // 음성 3: 빈 detail 또는 C0 ASCII 공백뿐인 detail(`: ` 뒤 `""`, `" "`, `\t`..=`\r`, `\x0B` VT 포함)은
        //         언랩하지 않고 원문 그대로 보존한다 (#133 validNB-2, #138).
        for b in 0u8..=u8::MAX {
            let expected = b == b' ' || (b'\t'..=b'\r').contains(&b);
            assert_eq!(
                is_ascii_c0_whitespace(b),
                expected,
                "C0 ASCII whitespace predicate mismatch at byte 0x{b:02X}"
            );
        }
        for empty_or_ws in [
            "failed after 6 attempts for https://example.test/a: ",
            "failed after 6 attempts for https://example.test/a:  ",
            "failed after 6 attempts for https://example.test/a:    ",
            "failed after 6 attempts for https://example.test/a: \t",
            "failed after 6 attempts for https://example.test/a: \n",
            "failed after 6 attempts for https://example.test/a: \x0B",
            "failed after 6 attempts for https://example.test/a: \x0C",
            "failed after 6 attempts for https://example.test/a: \r",
            "failed after 6 attempts for https://example.test/a: \t\r\n ",
            "failed after 6 attempts for https://example.test/a:  \t\x0B\r\n ",
            "failed after 6 attempts for https://example.test/a:  \t\n\x0B\x0C\r ",
        ] {
            assert_eq!(
                last_attempt_error(empty_or_ws),
                empty_or_ws,
                "음성 대조(빈/공백 detail 원문 보존): {empty_or_ws:?}"
            );
            assert!(failure_category(empty_or_ws).is_none());
        }
        let nested_empty =
            "failed after 6 attempts for https://example.test/a: failed after 3 attempts for https://example.test/b: ";
        assert_eq!(
            last_attempt_error(nested_empty),
            "failed after 3 attempts for https://example.test/b: "
        );
        assert!(failure_category(nested_empty).is_none());
        let nested_ws =
            "failed after 6 attempts for https://example.test/a: failed after 3 attempts for https://example.test/b:   ";
        assert_eq!(
            last_attempt_error(nested_ws),
            "failed after 3 attempts for https://example.test/b:   "
        );
        assert!(failure_category(nested_ws).is_none());
        let nested_vt =
            "failed after 6 attempts for https://example.test/a: failed after 3 attempts for https://example.test/b: \x0B";
        assert_eq!(
            last_attempt_error(nested_vt),
            "failed after 3 attempts for https://example.test/b: \x0B"
        );
        assert!(failure_category(nested_vt).is_none());
        let nested_mixed_vt =
            "failed after 6 attempts for https://example.test/a: failed after 3 attempts for https://example.test/b:  \t\x0B\x0C\r\n ";
        assert_eq!(
            last_attempt_error(nested_mixed_vt),
            "failed after 3 attempts for https://example.test/b:  \t\x0B\x0C\r\n "
        );
        assert!(failure_category(nested_mixed_vt).is_none());

        // 양성 경계 대조(#138 INV-10): C0 공백 범위 인접 바이트(`0x08`, `0x0E`, `0x1F`, `0x21`) 및
        // 비-ASCII 공백(NBSP `\u{00A0}`)은 C0 ASCII 공백이 아니므로 정상 언랩되며,
        // 비공백 문구와 VT가 함께 있는 detail 도 정상 언랩·분류된다.
        for non_ws_detail in ["\x08", "\x0E", "\x1F", "!", "\u{00A0}"] {
            let wrapped = format!(
                "failed after 6 attempts for https://example.test/a: failed after 2 attempts for https://example.test/b{non_ws_detail}: {non_ws_detail}"
            );
            assert_eq!(
                last_attempt_error(&wrapped),
                non_ws_detail,
                "양성 경계 대조(비공백 인접 바이트 정상 언랩): {non_ws_detail:?}"
            );
        }
        let vt_with_http500 =
            "failed after 6 attempts for https://example.test/outer: failed after 3 attempts for https://example.test/inner: HTTP 500 \x0B upstream";
        assert_eq!(last_attempt_error(vt_with_http500), "HTTP 500 \x0B upstream");
        assert_eq!(failure_category(vt_with_http500), Some("http_500"));
    }

    /// #119: 과거 실패 기록은 같은 스냅샷과 reuse_from 양쪽에서 읽고, 깨진 JSONL 은
    /// 오류로 멈춘다(fail-closed).
    #[test]
    fn issue_119_load_prior_failures_reads_both_dirs_and_fails_closed() {
        let tmp = std::env::temp_dir().join(format!("klaw_119_prior_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let out = tmp.join("snap/ordin");
        let prev = tmp.join("prev/ordin");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::create_dir_all(&prev).unwrap();
        std::fs::write(
            out.join("failed.jsonl"),
            "{\"serial\":\"2204403\",\"name\":\"a\",\"error\":\"HTTP 404\"}\n",
        )
        .unwrap();
        std::fs::write(
            prev.join("failed.jsonl"),
            "{\"serial\":\"2204403\",\"name\":\"a\",\"error\":\"HTTP 404\"}\n{\"serial\":\"2200181\",\"name\":\"b\",\"error\":\"HTTP 500\"}\n",
        )
        .unwrap();
        // 이전 스냅샷에서 결정적 unavailable 로 승격된 항목은 사유의 원 오류가
        // 반복 증거로 되살아난다. 명시 unavailable·범주 불일치는 되살리지 않는다.
        std::fs::write(
            prev.join("unavailable.jsonl"),
            concat!(
                "{\"serial\":\"203105\",\"name\":\"a\",\"category\":\"prec_kind_mismatch\",\"reason\":\"[prec_kind_mismatch] deterministic upstream failure repeated from prior run: body kind mismatch on <사건번호>: expected '92누1', got '92누3120'\"}\n",
                "{\"serial\":\"625429\",\"name\":\"b\",\"category\":\"nts_identity_mismatch\",\"reason\":\"[nts_identity_mismatch] deterministic upstream failure repeated from prior run: IDENTITY_MISMATCH: nts identity mismatch: expected ntstDcmId 24151, got missing\"}\n",
                "{\"serial\":\"1\",\"name\":\"c\",\"reason\":\"empty NTS content\"}\n",
                "{\"serial\":\"2\",\"name\":\"d\",\"category\":\"http_500\",\"reason\":\"[http_500] deterministic upstream failure repeated from prior run: HTTP 404 Not Found\"}\n",
                "{\"serial\":\"290519\",\"name\":\"e\",\"reason\":\"[unavailable_drift] catalog serial 290519 but body serial 293987 confirmed by in-run refetch: body serial mismatch on <법령일련번호>: expected '290519', got '293987'\"}\n",
            ),
        )
        .unwrap();
        let map = load_prior_failures(&out, Some(&prev)).unwrap();
        assert_eq!(map.get("2204403").map(Vec::len), Some(2));
        assert_eq!(map.get("2200181").map(Vec::len), Some(1));
        assert_eq!(
            map.get("203105").map(|v| v[0].as_str()),
            Some("body kind mismatch on <사건번호>: expected '92누1', got '92누3120'")
        );
        assert_eq!(
            map.get("625429").map(|v| v[0].as_str()),
            Some("IDENTITY_MISMATCH: nts identity mismatch: expected ntstDcmId 24151, got missing")
        );
        assert_eq!(
            map.get("290519").map(|v| v[0].as_str()),
            Some("body serial mismatch on <법령일련번호>: expected '290519', got '293987'"),
            "구 [unavailable_drift] 기록도 되살린다"
        );
        assert!(map.get("1").is_none(), "명시 unavailable 은 증거가 아니다");
        assert!(map.get("2").is_none(), "범주가 어긋난 사유는 되살리지 않는다");
        // 되살린 증거로 새 스냅샷 첫 실행에서 바로 분류된다(두 번 실행 진동 없음).
        let prec = find_target("prec").unwrap();
        assert!(deterministic_unavailable_reason(
            prec,
            "203105",
            "body kind mismatch on <사건번호>: expected '92누1', got '92누3120'",
            &map,
        )
        .is_some());
        assert!(load_prior_failures(&out, None).unwrap().get("2200181").is_none());
        // 깨진 JSONL 은 조용히 버리지 않는다.
        std::fs::write(out.join("failed.jsonl"), "not json\n").unwrap();
        assert!(load_prior_failures(&out, Some(&prev)).is_err());
        // serial 없는 unavailable 기록도 조용히 건너뛰지 않는다.
        let bad_unavail = tmp.join("bad_unavailable.jsonl");
        std::fs::write(&bad_unavail, "{\"name\":\"x\",\"reason\":\"old\"}\n").unwrap();
        assert!(parse_unavailable_entries(&bad_unavail).is_err());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// #119: unavailable 기록의 범주(새 필드·구 기록의 `[범주]` 접두사·명시 unavailable)와
    /// status 의 `unavailable_items` 전건 serial 정렬.
    #[test]
    fn issue_119_unavailable_records_carry_category_and_status_items_sorted() {
        let tmp = std::env::temp_dir().join(format!("klaw_119_unavail_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let p = tmp.join("unavailable.jsonl");
        let lines = [
            r#"{"serial":"B","name":"b","reason":"[http_500] deterministic upstream failure repeated from prior run: HTTP 500","eff":"20260101","route":"law"}"#,
            r#"{"serial":"A","name":"a","reason":"일치하는 법령이 없습니다","eff":"20260101","route":"law"}"#,
            r#"{"serial":"C","name":"c","reason":"[http_404] deterministic upstream failure repeated from prior run: HTTP 404","category":"http_404","eff":"20260101","route":"law"}"#,
        ];
        std::fs::write(&p, format!("{}\n", lines.join("\n"))).unwrap();
        let map = load_unavailable(&p).unwrap();
        let cat_of = |serial: &str| {
            map.get(&unavail_key(serial, "20260101", ROUTE_LAW))
                .map(|e| e.category.clone())
        };
        assert_eq!(cat_of("A").as_deref(), Some("explicit_unavailable"));
        assert_eq!(cat_of("B").as_deref(), Some("http_500"));
        assert_eq!(cat_of("C").as_deref(), Some("http_404"));
        assert!(unavailable_hit(&map, "A", "20260101", ROUTE_LAW));
        assert!(!unavailable_hit(&map, "A", "20270101", ROUTE_LAW));
        let items = load_unavailable_status_items(&p).unwrap();
        let serials: Vec<&str> = items.iter().map(|v| v["serial"].as_str().unwrap()).collect();
        assert_eq!(serials, vec!["A", "B", "C"], "serial 정렬");
        assert_eq!(items[0]["category"], "explicit_unavailable");
        assert_eq!(items[1]["category"], "http_500");
        assert_eq!(items[2]["category"], "http_404");
        assert!(items[1]["reason"].as_str().unwrap().starts_with("[http_500]"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// #119: 모의 DRF 서버 — 주어진 타깃의 목록은 200(list_xml), 본문은 body_xml(Some 이면 200,
    /// None 이면 HTTP 404)로 응답한다.
    async fn spawn_target_body_server(
        target: &'static str,
        list_xml: &'static str,
        body_xml: Option<&'static str>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/DRF");
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path_q = req
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("");
                    let parsed = Url::parse(&format!("http://localhost{path_q}")).unwrap();
                    let qp: HashMap<String, String> =
                        parsed.query_pairs().into_owned().collect();
                    let got_target = qp.get("target").map(String::as_str).unwrap_or("");
                    let ok_xml = |xml: &str| {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            xml.len(),
                            xml
                        )
                    };
                    let not_found = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
                    let resp = if parsed.path() == "/DRF/lawSearch.do" && got_target == target {
                        ok_xml(list_xml)
                    } else if parsed.path() == "/DRF/lawService.do" && got_target == target {
                        match body_xml {
                            Some(xml) => ok_xml(xml),
                            None => not_found,
                        }
                    } else {
                        not_found
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (base, handle)
    }

    /// 본문 요청마다 순서대로 다른 응답을 주는 모의 서버. 본문 요청 횟수도 센다.
    /// 재요청 복구/추가 요청 금지 같은 요청 횟수 자체가 계약인 경우에 쓴다.
    async fn spawn_target_body_sequence_server(
        target: &'static str,
        list_xml: &'static str,
        bodies: Vec<&'static str>,
    ) -> (String, tokio::task::JoinHandle<()>, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/DRF");
        let body_count = Arc::new(AtomicUsize::new(0));
        let count = body_count.clone();
        let bodies = Arc::new(bodies);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let count = count.clone();
                let bodies = bodies.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path_q = req
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("");
                    let parsed = Url::parse(&format!("http://localhost{path_q}")).unwrap();
                    let qp: HashMap<String, String> =
                        parsed.query_pairs().into_owned().collect();
                    let got_target = qp.get("target").map(String::as_str).unwrap_or("");
                    let ok_xml = |xml: &str| {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            xml.len(),
                            xml
                        )
                    };
                    let resp = if parsed.path() == "/DRF/lawSearch.do" && got_target == target {
                        ok_xml(list_xml)
                    } else if parsed.path() == "/DRF/lawService.do" && got_target == target {
                        let idx = count.fetch_add(1, Ordering::Relaxed);
                        ok_xml(bodies[idx.min(bodies.len() - 1)])
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_string()
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        (base, handle, body_count)
    }

    const ORDIN_119_LIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?><OrdinSearch><totalCnt>1</totalCnt><law><자치법규일련번호>2204403</자치법규일련번호><자치법규ID>38888</자치법규ID><자치법규명>시험조례</자치법규명><자치법규종류>조례</자치법규종류><시행일자>20260101</시행일자></law></OrdinSearch>"#;

    /// #119: prior failed.jsonl 에 같은 serial·같은 범주(http_404) 기록이 있으면 ordin 404 1건이
    /// unavailable 로 분류되어 phase=done, status unavailable_items 전건 기록,
    /// unavailable.jsonl 에 category 가 남는다. 두 번째 실행의 known_unavail 건너뛰기도
    /// status 에 전건 기록된다.
    #[tokio::test]
    async fn issue_119_prior_failure_turns_ordin_404_into_recorded_unavailable() {
        let (base, srv) = spawn_target_body_server("ordin", ORDIN_119_LIST, None).await;
        let tmp = std::env::temp_dir().join(format!("klaw_119_ordin_prior_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(snap.join("ordin")).unwrap();
        // 이전 실행이 남긴 같은 serial·같은 범주의 실패 기록.
        let prior_error = "failed after 6 attempts for https://example.test/DRF/lawService.do: HTTP 404 Not Found";
        std::fs::write(
            snap.join("ordin/failed.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({"serial": "2204403", "name": "시험조례", "error": prior_error})
            ),
        )
        .unwrap();

        let cfg = fetch_cfg(base, snap.clone());
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(50.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));

        run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("ordin").unwrap(),
            &shutdown,
        )
        .await
        .unwrap();

        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap.join("status.json")).unwrap())
                .unwrap();
        let ordin = &st["ordin"];
        assert_eq!(ordin["phase"], "done", "{ordin}");
        assert_eq!(ordin["unavailable"], 1, "{ordin}");
        assert_eq!(ordin["failed"], 0, "{ordin}");
        let items = ordin["unavailable_items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{ordin}");
        assert_eq!(items[0]["serial"], "2204403");
        assert_eq!(items[0]["category"], "http_404");
        let reason = items[0]["reason"].as_str().unwrap();
        assert!(
            reason.starts_with("[http_404] deterministic upstream failure repeated from prior run:"),
            "{reason}"
        );
        let rec_line = std::fs::read_to_string(snap.join("ordin/unavailable.jsonl"))
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .to_string();
        let rec: serde_json::Value = serde_json::from_str(&rec_line).unwrap();
        assert_eq!(rec["serial"], "2204403");
        assert_eq!(rec["category"], "http_404");
        assert!(
            !snap.join("ordin/failed.jsonl").exists(),
            "분류된 실패는 failed.jsonl 에 남지 않는다"
        );

        // 두 번째 실행: 기록된 serial 은 known_unavail 로 건너뛰지만 status 에는 전건 남는다.
        run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("ordin").unwrap(),
            &shutdown,
        )
        .await
        .unwrap();
        let st2: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap.join("status.json")).unwrap())
                .unwrap();
        assert_eq!(st2["ordin"]["phase"], "done", "{}", st2["ordin"]);
        assert_eq!(st2["ordin"]["unavailable"], 1);
        assert_eq!(st2["ordin"]["unavailable_items"].as_array().unwrap().len(), 1);
        assert_eq!(st2["ordin"]["unavailable_items"][0]["serial"], "2204403");
        assert_eq!(st2["ordin"]["unavailable_items"][0]["category"], "http_404");

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// #119: prior 증거가 없는 같은 ordin 404 는 failed/incomplete 로 남는다(일시 오류를
    /// unavailable 로 굳히지 않는다). 재시도 백오프(6회, 약 47초)가 길지만 같은 404 의
    /// 양성·음성 양쪽을 실제 경로로 확인한다.
    #[tokio::test]
    async fn issue_119_ordin_404_without_prior_evidence_stays_failed_incomplete() {
        let (base, srv) = spawn_target_body_server("ordin", ORDIN_119_LIST, None).await;
        let tmp = std::env::temp_dir().join(format!("klaw_119_ordin_noprior_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(snap.join("ordin")).unwrap();

        let cfg = fetch_cfg(base, snap.clone());
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(50.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));

        let err = run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("ordin").unwrap(),
            &shutdown,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("incomplete"), "{err}");
        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap.join("status.json")).unwrap())
                .unwrap();
        let ordin = &st["ordin"];
        assert_eq!(ordin["phase"], "incomplete", "{ordin}");
        assert_eq!(ordin["failed"], 1, "{ordin}");
        assert_eq!(ordin["unavailable"], 0, "{ordin}");
        assert_eq!(ordin["unavailable_items"].as_array().unwrap().len(), 0);
        assert!(!snap.join("ordin/unavailable.jsonl").exists());
        let failed = std::fs::read_to_string(snap.join("ordin/failed.jsonl")).unwrap();
        assert!(failed.contains("HTTP 404"), "{failed}");

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    const LSSTMD_119_LIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?><LsStmdSearch><totalCnt>1</totalCnt><law><법령일련번호>290519</법령일련번호><법령ID>001234</법령ID><법령명>시험법</법령명><법령구분명>법률</법령구분명><시행일자>20261002</시행일자></law></LsStmdSearch>"#;
    const LSSTMD_119_BODY: &str = r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보><법령일련번호>293987</법령일련번호><법령ID>001234</법령ID><법령명_한글>시험법</법령명_한글><시행일자>20270101</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조 목적</조문내용></조문단위></조문></법령>"#;
    const LSSTMD_VALID_BODY: &str = r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보><법령일련번호>290519</법령일련번호><법령ID>001234</법령ID><법령명_한글>시험법</법령명_한글><시행일자>20261002</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조 목적</조문내용></조문단위></조문></법령>"#;

    /// #119: lsStmd serial 드리프트는 과거 같은 got serial 기록이 있을 때만 unavailable
    /// (category=serial_drift) 로 분류되고 phase=done 이 된다. 본문은 한 번에 받으므로 빠르다.
    #[tokio::test]
    async fn issue_119_lsstmd_serial_drift_with_prior_evidence_becomes_unavailable() {
        let (base, srv) =
            spawn_target_body_server("lsStmd", LSSTMD_119_LIST, Some(LSSTMD_119_BODY)).await;
        let tmp = std::env::temp_dir().join(format!("klaw_119_lsstmd_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(snap.join("lsStmd")).unwrap();
        let prior_error = "body serial mismatch on <법령일련번호>: expected '290519', got '293987'";
        std::fs::write(
            snap.join("lsStmd/failed.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({"serial": "290519", "name": "시험법", "error": prior_error})
            ),
        )
        .unwrap();

        let cfg = fetch_cfg(base, snap.clone());
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(50.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));

        run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("lsStmd").unwrap(),
            &shutdown,
        )
        .await
        .unwrap();

        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap.join("status.json")).unwrap())
                .unwrap();
        let s = &st["lsStmd"];
        assert_eq!(s["phase"], "done", "{s}");
        assert_eq!(s["unavailable"], 1, "{s}");
        assert_eq!(s["failed"], 0, "{s}");
        assert_eq!(s["unavailable_items"][0]["serial"], "290519");
        assert_eq!(s["unavailable_items"][0]["category"], "serial_drift");
        let reason = s["unavailable_items"][0]["reason"].as_str().unwrap();
        assert!(
            reason.starts_with("[unavailable_drift] catalog serial 290519 but body serial 293987"),
            "{reason}"
        );
        assert!(
            !snap.join("lsStmd/body/290519.xml").exists(),
            "드리프트 본문을 현재 카탈로그 본문으로 쓰면 안 된다"
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn in_run_serial_drift_reason_requires_same_got_and_matrix_target() {
        let ls = find_target("lsStmd").unwrap();
        let first = "body serial mismatch on <법령일련번호>: expected '290519', got '293987'";
        let reason = in_run_serial_drift_reason(ls, "290519", first, first).unwrap();
        assert!(
            reason.starts_with(
                "[unavailable_drift] catalog serial 290519 but body serial 293987 confirmed by in-run refetch:"
            ),
            "{reason}"
        );
        // got serial 이 바뀌면 재현이 아니다.
        let other_got =
            "body serial mismatch on <법령일련번호>: expected '290519', got '294000'";
        assert!(in_run_serial_drift_reason(ls, "290519", first, other_got).is_none());
        // got 0(placeholder 계열)과 비드리프트 오류는 분류하지 않는다.
        let zero = "body serial mismatch on <법령일련번호>: expected '290519', got '0'";
        assert!(in_run_serial_drift_reason(ls, "290519", zero, zero).is_none());
        assert!(in_run_serial_drift_reason(ls, "290519", first, "HTTP 500").is_none());
        // 행렬 밖 타깃은 같은 드리프트가 재현돼도 분류하지 않는다.
        let law = find_target("law").unwrap();
        assert!(in_run_serial_drift_reason(law, "290519", first, first).is_none());
    }

    /// 과거 반복 증거가 없어도(과거에는 네트워크 오류만) 같은 실행 재요청에서
    /// 같은 드리프트가 재현되면 unavailable_drift 로 분류돼 done 이 된다 (#14).
    #[tokio::test]
    async fn lsstmd_serial_drift_confirmed_by_in_run_refetch_becomes_unavailable() {
        let (base, srv) =
            spawn_target_body_server("lsStmd", LSSTMD_119_LIST, Some(LSSTMD_119_BODY)).await;
        let tmp = std::env::temp_dir().join(format!("klaw_lsstmd_inrun_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(snap.join("lsStmd")).unwrap();
        // 과거 실패는 네트워크 오류뿐이라 같은 범주 반복 증거가 없다(실측 형태).
        std::fs::write(
            snap.join("lsStmd/failed.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({"serial": "290519", "name": "시험법", "error": "failed after 6 attempts: error sending request"})
            ),
        )
        .unwrap();

        let cfg = fetch_cfg(base, snap.clone());
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(50.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));
        run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("lsStmd").unwrap(),
            &shutdown,
        )
        .await
        .unwrap();

        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap.join("status.json")).unwrap())
                .unwrap();
        let s = &st["lsStmd"];
        assert_eq!(s["phase"], "done", "{s}");
        assert_eq!(s["unavailable"], 1, "{s}");
        assert_eq!(s["failed"], 0, "{s}");
        assert_eq!(s["unavailable_items"][0]["category"], "serial_drift");
        let reason = s["unavailable_items"][0]["reason"].as_str().unwrap();
        assert!(reason.contains("confirmed by in-run refetch"), "{reason}");
        assert!(!snap.join("lsStmd/body/290519.xml").exists());
        assert!(!snap.join("lsStmd/failed.jsonl").exists());

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 재요청이 정상 본문을 주면 unavailable 로 굳히지 않고 그 본문을 쓴다 (#14).
    /// 본문 요청은 최초 1회 + 확인 재요청 1회 = 2회여야 한다.
    #[tokio::test]
    async fn lsstmd_serial_drift_refetch_recovery_writes_valid_body() {
        let (base, srv, body_count) = spawn_target_body_sequence_server(
            "lsStmd",
            LSSTMD_119_LIST,
            vec![LSSTMD_119_BODY, LSSTMD_VALID_BODY],
        )
        .await;
        let tmp = std::env::temp_dir().join(format!("klaw_lsstmd_recover_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(snap.join("lsStmd")).unwrap();
        std::fs::write(
            snap.join("lsStmd/failed.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({"serial": "290519", "name": "시험법", "error": "failed after 6 attempts: error sending request"})
            ),
        )
        .unwrap();

        let cfg = fetch_cfg(base, snap.clone());
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(50.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));
        run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("lsStmd").unwrap(),
            &shutdown,
        )
        .await
        .unwrap();

        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap.join("status.json")).unwrap())
                .unwrap();
        let s = &st["lsStmd"];
        assert_eq!(s["phase"], "done", "{s}");
        assert_eq!(s["unavailable"], 0, "{s}");
        assert_eq!(s["failed"], 0, "{s}");
        let body = std::fs::read_to_string(snap.join("lsStmd/body/290519.xml")).unwrap();
        assert!(body.contains("<법령일련번호>290519</법령일련번호>"), "{body}");
        assert_eq!(
            body_count.load(Ordering::Relaxed),
            2,
            "최초 요청 + 확인 재요청"
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 과거 반복 증거가 이미 있으면 확인 재요청을 하지 않는다 (#14).
    /// 두 번째 응답이 정상 본문이어도 요청 횟수는 1회이고 unavailable 로 분류된다.
    #[tokio::test]
    async fn lsstmd_serial_drift_with_prior_evidence_does_not_refetch() {
        let (base, srv, body_count) = spawn_target_body_sequence_server(
            "lsStmd",
            LSSTMD_119_LIST,
            vec![LSSTMD_119_BODY, LSSTMD_VALID_BODY],
        )
        .await;
        let tmp = std::env::temp_dir().join(format!("klaw_lsstmd_norefetch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(snap.join("lsStmd")).unwrap();
        let prior_error =
            "body serial mismatch on <법령일련번호>: expected '290519', got '293987'";
        std::fs::write(
            snap.join("lsStmd/failed.jsonl"),
            format!(
                "{}\n",
                serde_json::json!({"serial": "290519", "name": "시험법", "error": prior_error})
            ),
        )
        .unwrap();

        let cfg = fetch_cfg(base, snap.clone());
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(50.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));
        run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("lsStmd").unwrap(),
            &shutdown,
        )
        .await
        .unwrap();

        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap.join("status.json")).unwrap())
                .unwrap();
        let s = &st["lsStmd"];
        assert_eq!(s["phase"], "done", "{s}");
        assert_eq!(s["unavailable"], 1, "{s}");
        assert_eq!(s["failed"], 0, "{s}");
        assert!(!snap.join("lsStmd/body/290519.xml").exists());
        assert_eq!(
            body_count.load(Ordering::Relaxed),
            1,
            "과거 증거가 있으면 추가 요청 금지"
        );

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 재요청의 두 번째 오류가 다른 got 이면 확인이 아니므로 원래 failed 를
    /// 유지한다. 호출부가 첫 오류를 다시 넘기는 배선 오류를 고정한다 (#14).
    #[tokio::test]
    async fn lsstmd_serial_drift_refetch_other_got_stays_failed() {
        const OTHER_GOT_BODY: &str = r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보><법령일련번호>294000</법령일련번호><법령ID>001234</법령ID><법령명_한글>시험법</법령명_한글><시행일자>20270101</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조 목적</조문내용></조문단위></조문></법령>"#;
        let (base, srv, body_count) = spawn_target_body_sequence_server(
            "lsStmd",
            LSSTMD_119_LIST,
            vec![LSSTMD_119_BODY, OTHER_GOT_BODY],
        )
        .await;
        let tmp = std::env::temp_dir().join(format!("klaw_lsstmd_othergot_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(snap.join("lsStmd")).unwrap();

        let cfg = fetch_cfg(base, snap.clone());
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(50.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));
        let err = run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("lsStmd").unwrap(),
            &shutdown,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("incomplete"), "{err}");

        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap.join("status.json")).unwrap())
                .unwrap();
        let s = &st["lsStmd"];
        assert_eq!(s["phase"], "incomplete", "{s}");
        assert_eq!(s["unavailable"], 0, "{s}");
        assert_eq!(s["failed"], 1, "{s}");
        assert!(!snap.join("lsStmd/body/290519.xml").exists());
        assert_eq!(body_count.load(Ordering::Relaxed), 2);
        let failed = std::fs::read_to_string(snap.join("lsStmd/failed.jsonl")).unwrap();
        assert!(failed.contains("293987"), "원래 드리프트 오류 유지: {failed}");

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// 비-행렬 타깃(law)의 serial 드리프트는 확인 재요청을 하지 않는다 (#14).
    /// 두 번째 응답이 정상 본문이어도 요청 횟수는 1회이고 failed 로 남는다.
    #[tokio::test]
    async fn law_serial_drift_does_not_refetch() {
        const LAW_LIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>1</totalCnt><law><법령일련번호>290519</법령일련번호><법령ID>001234</법령ID><법령명한글>시험법</법령명한글><법령구분명>법률</법령구분명><시행일자>20261002</시행일자></law></LawSearch>"#;
        let (base, srv, body_count) = spawn_target_body_sequence_server(
            "law",
            LAW_LIST,
            vec![LSSTMD_119_BODY, LSSTMD_VALID_BODY],
        )
        .await;
        let tmp = std::env::temp_dir().join(format!("klaw_law_norefetch_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(snap.join("law")).unwrap();
        let cfg = fetch_cfg(base, snap.clone());
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(50.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));
        let err = run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("law").unwrap(),
            &shutdown,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("incomplete"), "{err}");
        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap.join("status.json")).unwrap())
                .unwrap();
        assert_eq!(st["law"]["failed"], 1, "{}", st["law"]);
        assert_eq!(st["law"]["unavailable"], 0, "{}", st["law"]);
        assert_eq!(
            body_count.load(Ordering::Relaxed),
            1,
            "비-행렬 타깃은 확인 재요청 금지"
        );
        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    const BAIPVCS_119_LIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?><BaiPvcsSearch><totalCnt>1</totalCnt><baiPvcs><감사원사전컨설팅의견서일련번호>5001</감사원사전컨설팅의견서일련번호><의견서명>시험 의견서</의견서명><접수번호>제2026-1호</접수번호><회신일자>20260101</회신일자></baiPvcs></BaiPvcsSearch>"#;
    const BAIPVCS_119_BODY: &str = r#"<?xml version="1.0" encoding="UTF-8"?><BaiPvcsService><감사원사전컨설팅의견서일련번호>5001</감사원사전컨설팅의견서일련번호><회신일자>20260101</회신일자><의견서명>시험 의견서</의견서명><내용>R&D 사업 & 추진 계획</내용></BaiPvcsService>"#;

    /// #119: baiPvcs 본문 텍스트의 bare `&` 는 이스케이프 재파싱이 전건 대조(Valid)를
    /// 통과할 때만 수리본을 본문 파일에 쓰고 phase=done 이 된다. 원본 ill-formed 를
    /// 본문으로 쓰지 않는다.
    #[tokio::test]
    async fn issue_119_bai_pvcs_bare_ampersand_body_is_repaired_and_written() {
        let (base, srv) =
            spawn_target_body_server("baiPvcs", BAIPVCS_119_LIST, Some(BAIPVCS_119_BODY)).await;
        let tmp = std::env::temp_dir().join(format!("klaw_119_baipvcs_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let snap = tmp.join("snap");
        std::fs::create_dir_all(snap.join("baiPvcs")).unwrap();

        let cfg = fetch_cfg(base, snap.clone());
        let client = Client::new();
        let limiter = Arc::new(RateLimiter::new(50.0));
        let status = Arc::new(StatusStore::new(&snap));
        let shutdown = Arc::new(AtomicBool::new(false));

        run_target(
            &client,
            &limiter,
            &status,
            &cfg,
            find_target("baiPvcs").unwrap(),
            &shutdown,
        )
        .await
        .unwrap();

        let st: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(snap.join("status.json")).unwrap())
                .unwrap();
        assert_eq!(st["baiPvcs"]["phase"], "done", "{}", st["baiPvcs"]);
        assert_eq!(st["baiPvcs"]["failed"], 0, "{}", st["baiPvcs"]);
        let body = std::fs::read_to_string(snap.join("baiPvcs/body/5001.xml")).unwrap();
        assert!(body.contains("R&amp;D 사업 &amp; 추진 계획"), "{body}");
        assert!(matches!(validate_xml(body.as_bytes()), XmlVerdict::Valid));
        let manifest = std::fs::read_to_string(snap.join("baiPvcs/manifest.jsonl")).unwrap();
        assert_eq!(manifest.lines().count(), 1);

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
