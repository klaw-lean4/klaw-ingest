use crate::targets::{SerialSpec, TargetSpec};
use anyhow::{anyhow, Result};
use klaw_xml::kdocs::{DANGI_MAX_GY, DANGI_MIN_GY, DANGI_OFFSET};
use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogItem {
    pub serial: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub body_id: Option<String>,
    pub law_id: String,
    pub name: String,
    pub kind: String,
    pub eff: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub detail_link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub org_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub org_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub evt_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub evt_kind_code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XmlVerdict {
    Valid,
    HtmlError(String),
    Unavailable(String),
    ApiError(String),
    Invalid(String),
}

fn trim_xml_prefix(bytes: &[u8]) -> &[u8] {
    let mut s = bytes;
    if s.starts_with(&[0xEF, 0xBB, 0xBF]) {
        s = &s[3..];
    }
    while let Some(&b) = s.first() {
        if b == b' ' || b == b'\t' || b == b'\r' || b == b'\n' {
            s = &s[1..];
        } else {
            break;
        }
    }
    s
}

/// 속성 값의 엔티티를 해석하고 중복 속성을 거부한다 (#767). `quick-xml` 은 중복 속성을
/// 이터레이터에서 오류로 돌려주는데, 검증기가 속성을 아예 읽지 않으면 그 오류가 버려진다.
fn check_attributes(e: &quick_xml::events::BytesStart) -> std::result::Result<(), String> {
    for attr in e.attributes() {
        let attr = attr.map_err(|err| format!("XML attribute error: {err}"))?;
        attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|err| format!("XML attribute value decode error: {err}"))?;
    }
    Ok(())
}

/// XML 1.0 Char (nts.rs·klaw-xml dom.rs `is_xml_char` 와 동일 범위).
/// nts.rs 는 별도 바이너리(nts_main)에도 포함돼 이 모듈을 공유할 수 없어 같은 정의를 둔다.
fn is_xml_char(c: char) -> bool {
    matches!(c as u32, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
}

/// quick-xml 0.42 부터 `&...;` 는 `Event::GeneralRef` 로 따로 온다. 정의된 XML 엔티티 다섯 개와
/// XML Char 인 문자 참조(`&#N;`·`&#xH;`)만 풀고, `&#1;` 같은 비-XML 문자 참조와 미정의
/// 엔티티는 오류로 돌려준다 (#767).
pub(crate) fn resolve_general_ref(r: &quick_xml::events::BytesRef) -> std::result::Result<String, String> {
    match r.resolve_char_ref().map_err(|err| err.to_string())? {
        Some(ch) if is_xml_char(ch) => Ok(ch.to_string()),
        Some(_) => Err(format!(
            "invalid xmlChar value in character reference `{}`",
            r.as_ref()
        )),
        None => quick_xml::escape::resolve_predefined_entity(r.as_ref())
            .map(str::to_string)
            .ok_or_else(|| format!("unrecognized entity `{}`", r.as_ref())),
    }
}

/// 깊은 곳의 메시지를 오류로 판정할 때 쓰는 말. 인증·한도 실패를 확실히 가리키는 것만 둔다.
fn strong_error_phrase(v: &str) -> Option<&'static str> {
    for phrase in [
        "사용자 정보 검증",
        "등록되지 않은",
        "허용되지 않",
        "호출 한도",
        "트래픽 초과",
        "인증키",
        "OPEN API",
    ] {
        if v.contains(phrase) {
            return Some(phrase);
        }
    }
    None
}

const MAX_STATUS_TEXT_BYTES: usize = 4096;

fn push_capped(dst: &mut String, src: &str, cap: usize) {
    if dst.len() >= cap {
        return;
    }
    let rem = cap - dst.len();
    if src.len() <= rem {
        dst.push_str(src);
    } else {
        let mut end = rem;
        while end > 0 && !src.is_char_boundary(end) {
            end -= 1;
        }
        dst.push_str(&src[..end]);
    }
}

fn is_error_root_name(root_lc: &str) -> bool {
    matches!(
        root_lc,
        "error" | "openapierror" | "openapi_service_response" | "exception" | "serviceerror"
    )
}

fn is_status_code_tag(tag: &str) -> bool {
    tag.eq_ignore_ascii_case("resultcode")
        || tag.eq_ignore_ascii_case("returncode")
        || tag.eq_ignore_ascii_case("returnreasoncode")
        || tag.eq_ignore_ascii_case("errorcode")
        || tag.eq_ignore_ascii_case("errcode")
}

fn is_status_message_tag(tag: &str) -> bool {
    tag == "오류메시지"
        || tag.eq_ignore_ascii_case("msg")
        || tag.eq_ignore_ascii_case("message")
        || tag.eq_ignore_ascii_case("resultmsg")
        || tag.eq_ignore_ascii_case("errmsg")
        || tag.eq_ignore_ascii_case("errormsg")
        || tag.eq_ignore_ascii_case("returnauthmsg")
        || tag.eq_ignore_ascii_case("authmsg")
        || tag.eq_ignore_ascii_case("error")
}

fn top_status_fields_join(fields: &[(String, String, usize)]) -> String {
    fields
        .iter()
        .filter(|(_, _, depth)| *depth <= 3)
        .map(|(_, v, _)| v.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Validates that `bytes` is well-formed XML, not an HTML error page, and checks
/// for explicit law.go.kr "unavailable" payloads.
pub fn validate_xml(bytes: &[u8]) -> XmlVerdict {
    if bytes.len() < 40 {
        return XmlVerdict::Invalid(format!("empty/short response ({} bytes)", bytes.len()));
    }
    let trimmed = trim_xml_prefix(bytes);
    let head_len = trimmed.len().min(128);
    let head_lower = String::from_utf8_lossy(&trimmed[..head_len]).to_ascii_lowercase();
    if head_lower.starts_with("<!doctype html") || head_lower.starts_with("<html") {
        return XmlVerdict::HtmlError("received HTML instead of API XML".to_string());
    }

    let mut reader = Reader::from_reader(trimmed);
    reader.config_mut().trim_text(false);

    let mut buf = Vec::new();
    let mut root_tag: Option<String> = None;
    let mut root_is_error = false;
    let mut root_is_law = false;
    let mut root_count: usize = 0;
    let mut root_child_elements: usize = 0;
    let mut root_text = String::new();
    let mut saw_elaw_section = false;
    // (태그, 상한 4KiB 텍스트 표본) — 대형 본문에서 조상마다 전체 텍스트를 중복 복사하지 않는다 (#767).
    let mut stack: Vec<(String, String)> = Vec::new();
    // 오류·상태 후보 필드만 모으되 메시지·코드 태그는 개수 상한 없이 끝까지 추적한다 (#767).
    let mut status_fields: Vec<(String, String, usize)> = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                if let Err(msg) = check_attributes(&e) {
                    return XmlVerdict::Invalid(msg);
                }
                let name = e.name().as_ref().to_owned();
                let depth = stack.len();
                if depth == 0 {
                    root_count += 1;
                    if root_count > 1 {
                        return XmlVerdict::Invalid(format!(
                            "multiple XML root elements (<{}> and <{name}>)",
                            root_tag.as_deref().unwrap_or("")
                        ));
                    }
                    if name.eq_ignore_ascii_case("html") {
                        return XmlVerdict::HtmlError("received <html> root instead of API XML".to_string());
                    }
                    root_is_error = is_error_root_name(&name.to_ascii_lowercase());
                    root_is_law = name == "Law";
                    root_tag = Some(name.clone());
                } else if depth == 1 {
                    root_child_elements += 1;
                    if matches!(name.as_str(), "InfSection" | "JoSection") {
                        saw_elaw_section = true;
                    }
                }
                stack.push((name, String::new()));
            }
            Ok(Event::Empty(e)) => {
                if let Err(msg) = check_attributes(&e) {
                    return XmlVerdict::Invalid(msg);
                }
                let name = e.name().as_ref().to_owned();
                let depth = stack.len();
                if depth == 0 {
                    root_count += 1;
                    if root_count > 1 {
                        return XmlVerdict::Invalid(format!(
                            "multiple XML root elements (<{}> and <{name}/>)",
                            root_tag.as_deref().unwrap_or("")
                        ));
                    }
                    if name.eq_ignore_ascii_case("html") {
                        return XmlVerdict::HtmlError("received <html> root instead of API XML".to_string());
                    }
                    root_is_error = is_error_root_name(&name.to_ascii_lowercase());
                    root_is_law = name == "Law";
                    root_tag = Some(name);
                } else if depth == 1 {
                    root_child_elements += 1;
                }
            }
            Ok(Event::End(_)) => {
                let Some((tname, ttext)) = stack.pop() else {
                    return XmlVerdict::Invalid("unexpected closing tag".to_string());
                };
                let closed_depth = stack.len();
                if closed_depth >= 1 {
                    let keep_for_status = is_status_message_tag(&tname)
                        || (closed_depth <= 3 && is_status_code_tag(&tname))
                        || ((root_is_error || (root_is_law && closed_depth <= 3))
                            && status_fields.len() < 64);
                    if keep_for_status {
                        let val = ttext.trim().to_string();
                        if !val.is_empty() {
                            status_fields.push((tname, val, closed_depth));
                        }
                    }
                    if let Some(parent) = stack.last_mut() {
                        push_capped(&mut parent.1, &ttext, MAX_STATUS_TEXT_BYTES);
                    }
                }
            }
            Ok(Event::Text(e)) => {
                let t: &str = e.as_ref();
                if stack.is_empty() && !t.trim().is_empty() {
                    return XmlVerdict::Invalid("non-whitespace text outside XML root".to_string());
                }
                if stack.len() == 1 && root_child_elements == 0 {
                    push_capped(&mut root_text, t, MAX_STATUS_TEXT_BYTES);
                }
                if let Some(top) = stack.last_mut() {
                    push_capped(&mut top.1, t, MAX_STATUS_TEXT_BYTES);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                // 엔티티 해석 실패(미정의 엔티티)를 버리면 손상 본문이 통과한다 (#767).
                let t = match resolve_general_ref(&r) {
                    Ok(t) => t,
                    Err(err) => {
                        return XmlVerdict::Invalid(format!("XML text decode error: {err}"));
                    }
                };
                if stack.is_empty() && !t.trim().is_empty() {
                    return XmlVerdict::Invalid("non-whitespace text outside XML root".to_string());
                }
                if stack.len() == 1 && root_child_elements == 0 {
                    push_capped(&mut root_text, &t, MAX_STATUS_TEXT_BYTES);
                }
                if let Some(top) = stack.last_mut() {
                    push_capped(&mut top.1, &t, MAX_STATUS_TEXT_BYTES);
                }
            }
            Ok(Event::CData(e)) => {
                if stack.is_empty() {
                    return XmlVerdict::Invalid("CDATA outside XML root".to_string());
                }
                let s: &str = e.as_ref();
                if stack.len() == 1 && root_child_elements == 0 {
                    push_capped(&mut root_text, s, MAX_STATUS_TEXT_BYTES);
                }
                if let Some(top) = stack.last_mut() {
                    push_capped(&mut top.1, s, MAX_STATUS_TEXT_BYTES);
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return XmlVerdict::Invalid(format!("XML parse error: {e}"));
            }
            _ => {}
        }
        buf.clear();
    }

    if !stack.is_empty() {
        return XmlVerdict::Invalid("unclosed XML tag".to_string());
    }
    let Some(root) = root_tag else {
        return XmlVerdict::Invalid("no XML root element".to_string());
    };

    let root_lc = root.to_ascii_lowercase();
    if matches!(
        root_lc.as_str(),
        "error" | "openapierror" | "openapi_service_response" | "exception" | "serviceerror"
    ) {
        let detail = status_fields
            .iter()
            .map(|(k, v, _)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        let msg = if detail.is_empty() { root_text.trim().to_string() } else { detail };
        return XmlVerdict::ApiError(format!("API error XML root <{root}>: {msg}"));
    }

    // <Law> 루트는 영문법령(<InfSection>/<JoSection>)을 제외하면 law.go.kr 오류/미존재 래퍼로 쓰인다 (#588).
    if root == "Law" && !saw_elaw_section {
        let combined = if root_child_elements == 0 {
            root_text.trim().to_string()
        } else {
            top_status_fields_join(&status_fields)
        };
        if combined.contains("없습니다") || combined.contains("존재하지 않") || combined.contains("데이터가 없") {
            return XmlVerdict::Unavailable(combined);
        }
        return XmlVerdict::ApiError(format!("API <Law> error payload: {combined}"));
    }

    if root_child_elements == 0 {
        let msg = root_text.trim();
        if (root == "Error" || root == "error" || root.ends_with("Service"))
            && (msg.contains("없습니다")
                || msg.contains("존재하지 않")
                || msg.contains("데이터가 없"))
        {
            return XmlVerdict::Unavailable(msg.to_string());
        }
        return XmlVerdict::Invalid(format!("empty XML root <{root}> without child elements"));
    }

    for (k, v, depth) in &status_fields {
        let kl = k.to_ascii_lowercase();
        let vl = v.to_ascii_lowercase();
        // 오류 코드는 루트 근처(1~3단계)만 본다. 본문 내용이 우연히 같은 이름을 가질 수 있다.
        if *depth <= 3
            && matches!(kl.as_str(), "resultcode" | "returncode" | "returnreasoncode" | "errorcode" | "errcode")
            && !matches!(vl.as_str(), "0" | "00" | "200" | "ok" | "success" | "normal_service")
        {
            return XmlVerdict::ApiError(format!("API error code {k}={v}"));
        }
        if matches!(
            kl.as_str(),
            "msg" | "message" | "resultmsg" | "errmsg" | "errormsg" | "returnauthmsg" | "authmsg" | "error" | "오류메시지"
        ) {
            // 루트 바로 아래(1단계)의 메시지는 전체 판정을 적용한다.
            if *depth == 1 {
                if v.contains("없습니다") || v.contains("존재하지 않") || v.contains("데이터가 없") {
                    return XmlVerdict::Unavailable(v.clone());
                }
                if v.contains("사용자 정보 검증")
                    || v.contains("인증")
                    || v.contains("권한")
                    || v.contains("등록되지 않은")
                    || v.contains("허용되지 않")
                    || v.contains("호출 한도")
                    || v.contains("트래픽")
                    || v.contains("오류")
                    || v.contains("실패")
                    || v.contains("잘못된")
                    || vl.contains("auth")
                    || vl.contains("invalid")
                    || vl.contains("denied")
                    || vl.contains("error")
                {
                    return XmlVerdict::ApiError(format!("API error message {k}={v}"));
                }
            } else if let Some(phrase) = strong_error_phrase(v) {
                // 깊은 곳의 메시지는 인증·한도 실패를 확실히 가리키는 말일 때만 오류로 본다.
                // 본문 안의 `<msg>인증 정보 확인</msg>` 같은 정상 텍스트를 오판하지 않기 위해서다 (#767).
                return XmlVerdict::ApiError(format!("API error message {k}={v} ({phrase})"));
            }
        }
    }

    XmlVerdict::Valid
}

fn norm_ws_stripped(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn norm_ymd8(s: &str) -> Option<String> {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    (digits.len() == 8).then_some(digits)
}

/// `YYYYMMDD` 가 실제 달력 날짜인지 (INV-06 엄격한 날짜 검증).
fn is_valid_ymd8(ymd: &str) -> bool {
    if ymd.len() != 8 || !ymd.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let year: u32 = ymd[0..4].parse().unwrap_or(0);
    let month: u32 = ymd[4..6].parse().unwrap_or(0);
    let day: u32 = ymd[6..8].parse().unwrap_or(0);
    if year == 0 || !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        _ => 28,
    };
    day <= days_in_month
}

/// `law` 카탈로그의 `eff`(시행일자)와 본문 `<시행일자>` 는 같은 공포의 서로 다른
/// 시행 단계 날짜일 수 있다. 카탈로그 `eff` 가 시행예정 단계를 가리키면 본문(현행
/// 단계)이 과거이고, 반대 단계 조합에서는 본문이 미래일 수도 있다 (#14, 구 스냅샷
/// 전수 대조에서 양방향 불일치가 모두 실측됐다). 날짜는 `law` 의 버전 신원이 아니므로
/// 불일치 허용 범위를 아래로 최소로 좁힌다:
///
/// - 타깃은 `law` 뿐이다. `eflaw_*` 는 `efYd=eff` 로 해당 단계 본문을 직접
///   요청하므로 정확 일치를 유지하고, `prec`/`detc` 등 선고·종국·의결일자도
///   정확 일치를 유지한다. 다른 시행일자 타깃(`admrul`/`ordin` 등)은 구 스냅샷
///   전수 대조에서 정확 일치가 성립해 그대로 유지한다.
/// - 본문 날짜와 카탈로그 `eff` 가 모두 실제 달력 날짜여야 한다.
/// - 버전 신원은 요청 serial(MST)과 본문 `<법령ID>`·종류가 근거다. 실제 `law`
///   본문 기본정보에는 `<법령일련번호>` 가 없어 serial 태그 존재를 요구할 수 없고,
///   대신 `<법령ID>`·종류 태그가 실제로 존재해 전부 카탈로그와 일치할 때만
///   허용한다. serial 태그가 있는 본문은 그 값도 전부 일치해야 한다.
/// - 날짜·law_id·종류 값에 서로 다른 값이 섞여 있으면 허용하지 않는다.
/// - 날짜 격차의 크기나 방향에는 상한·하한을 두지 않는다(의도). 구 스냅샷 전수
///   대조에서 불일치 249건이 본문<eff 221건·본문>eff 28건으로 양방향 모두
///   실측됐고, `law` 본문 시행일자는 버전 신원이 아니어서 격차로 판본의 참·거짓을
///   가를 근거가 없다. 안전성은 날짜 근접성이 아니라 요청 serial(MST)·본문
///   `<법령ID>`·종류 일치와 아래 `require_xml_date` 게이트가 담당한다.
///
/// 호출자는 카탈로그로 `eff` 불변이 확인된 캐시 재사용과 방금 받은 본문에만
/// 이 허용을 적용하고, 출처가 확인되지 않은 캐시(`require_xml_date`)에는
/// 적용하지 않아 낡은 본문을 새것으로 인정하는 과소무효화를 막는다. 카탈로그에서
/// serial 이나 `eff` 가 바뀌면 재사용이 끊기고 새로 받으므로, 이 허용이 낡은
/// 판본을 새 판본으로 인정하는 경로는 없다.
fn law_body_date_differs_from_catalog_eff_allowed(
    spec: &TargetSpec,
    top_fields: &HashMap<String, Vec<String>>,
    item: &CatalogItem,
    expected_serial: &str,
    want_ymd: &str,
    body_ymd: &str,
    date_vals: &[String],
) -> bool {
    if spec.dir_name != "law"
        || !is_valid_ymd8(want_ymd)
        || !is_valid_ymd8(body_ymd)
        || body_ymd == want_ymd
    {
        return false;
    }
    // 날짜 값이 하나로 확정되지 않으면(다른 값 혼입·해석 불가 값) 허용하지 않는다.
    if date_vals
        .iter()
        .any(|v| norm_ymd8(v).as_deref() != Some(body_ymd))
    {
        return false;
    }
    // 실제 law 본문에는 법령일련번호 태그가 없다. 있는 경우에만 전부 일치를 요구한다.
    if let Some(serial_vals) = top_fields.get("법령일련번호").filter(|v| !v.is_empty()) {
        if !serial_vals
            .iter()
            .all(|v| serial_matches_item(v, expected_serial, item))
        {
            return false;
        }
    }
    if item.law_id.is_empty() {
        return false;
    }
    let Some(law_id_vals) = top_fields.get("법령ID").filter(|v| !v.is_empty()) else {
        return false;
    };
    if !law_id_vals.iter().all(|v| v == &item.law_id) {
        return false;
    }
    let want_kind = norm_ws_stripped(&item.kind);
    if want_kind.is_empty() {
        return false;
    }
    let mut saw_kind = false;
    for kt in body_kind_tags(spec) {
        if let Some(vals) = top_fields.get(*kt) {
            for v in vals {
                let nv = norm_ws_stripped(v);
                if nv.is_empty() {
                    continue;
                }
                saw_kind = true;
                if nv != want_kind {
                    return false;
                }
            }
        }
    }
    saw_kind
}

fn required_body_identity_tags(spec: &TargetSpec) -> &'static [&'static str] {
    match spec.dir_name {
        "law" | "eflaw_current" | "eflaw_upcoming" | "eflaw_history" | "lsStmd" | "lsDelegated" => {
            &["법령일련번호", "법령ID"]
        }
        "elaw" => &["lsId", "법령ID", "법령일련번호"],
        "admrul" | "school" | "public" | "pi" => &["행정규칙일련번호", "행정규칙ID"],
        "ordin" => &["자치법규일련번호", "자치법규ID"],
        "prec" => &["판례정보일련번호", "판례일련번호"],
        "detc" => &["헌재결정례일련번호"],
        "expc" => &["법령해석례일련번호"],
        d if d.ends_with("CgmExpc") => &["법령해석일련번호", "법령해석례일련번호"],
        "decc" => &["행정심판례일련번호", "행정심판재결례일련번호"],
        d if d.ends_with("SpecialDecc") => &["특별행정심판재결례일련번호"],
        "acr" | "ecc" | "eiac" | "fsc" | "ftc" | "iaciac" | "kcc" | "nhrck" | "nlrc" | "oclt"
        | "ppc" | "sfc" => &["결정문일련번호"],
        "baiPvcs" => &["감사원사전컨설팅의견서일련번호"],
        "trty" => &["조약일련번호", "조약번호"],
        "lstrm" => &["법령용어일련번호", "법령용어ID"],
        "oldAndNew" => &["법령일련번호", "신구법일련번호", "법령ID", "신구법ID"],
        "admrulOldAndNew" => &["행정규칙일련번호", "신구법일련번호", "행정규칙ID", "신구법ID"],
        "thdCmp_cite" => &["삼단비교일련번호", "법령일련번호", "법령ID", "시행령ID", "시행규칙ID"],
        "thdCmp_deleg" => &["삼단비교일련번호", "법령일련번호", "법령ID"],
        "lsRlt" => &["기준법령ID"],
        "lstrmRlt" | "lstrmRltJo" => &["법령용어명"],
        "dlytrmRlt" => &["일상용어명"],
        _ => &[],
    }
}

/// `prec` 카탈로그 선고일자는 서기인데 1961년 이전 판례 본문 `<선고일자>` 는
/// 단기(檀紀) 연도로 적혀 있어 정확 일치가 성립하지 않는다 (#14, 2026-12-31
/// 스냅샷 `prec` 실패 92건 중 44건이 전부 이 형태였다: 카탈로그 1951~1960년,
/// 본문 연도 = 카탈로그 연도 + 2333, 월·일 동일). 허용 범위를 최소로 좁힌다:
///
/// - 타깃은 `prec` 뿐이다. 다른 타깃 날짜는 정확 일치를 유지한다.
/// - 카탈로그 연도는 단기 환원 범위(`DANGI_MIN_GY..=DANGI_MAX_GY`, 서기 1900~1961년)여야 하고,
///   본문 연도는 정확히 카탈로그 연도 + 2333 이어야 하며 월·일이 같아야 한다. 카탈로그 날짜는
///   실제 달력 날짜여야 한다(윤년 판정은 서기 연도 기준).
/// - 버전 신원은 serial 이 근거다. 본문에 `<판례정보일련번호>` 또는
///   `<판례일련번호>` 가 실제로 존재해 전부 카탈로그와 일치할 때만 허용한다.
/// - 선고일자 값에 서로 다른 값이 섞여 있으면 허용하지 않는다.
/// - 본문 XML 은 원문 그대로 보존되므로 단기 표기가 침묵 변환되지 않는다.
fn prec_dangi_date_allowed(
    spec: &TargetSpec,
    top_fields: &HashMap<String, Vec<String>>,
    item: &CatalogItem,
    expected_serial: &str,
    want_ymd: &str,
    body_ymd: &str,
    date_vals: &[String],
) -> bool {
    if spec.dir_name != "prec" || !is_valid_ymd8(want_ymd) || body_ymd.len() != 8 {
        return false;
    }
    let (Ok(want_year), Ok(body_year)) =
        (want_ymd[0..4].parse::<u32>(), body_ymd[0..4].parse::<u32>())
    else {
        return false;
    };
    if !(DANGI_MIN_GY..=DANGI_MAX_GY).contains(&want_year)
        || body_year != want_year + DANGI_OFFSET
        || body_ymd[4..8] != want_ymd[4..8]
    {
        return false;
    }
    if date_vals
        .iter()
        .any(|v| norm_ymd8(v).as_deref() != Some(body_ymd))
    {
        return false;
    }
    let mut saw_serial = false;
    for stag in ["판례정보일련번호", "판례일련번호"] {
        if let Some(vals) = top_fields.get(stag).filter(|v| !v.is_empty()) {
            saw_serial = true;
            if !vals
                .iter()
                .all(|v| serial_matches_item(v, expected_serial, item))
            {
                return false;
            }
        }
    }
    saw_serial
}

/// `ftc`/`ppc` 위원회 본문은 날짜 필드를 두 개 갖는다. 목록의 시행일자(`eff`)는
/// 본문의 대체 날짜 필드(`ftc`=`결정일자`, `ppc`=`의결연월일`)와 일치하는데, 날짜
/// 대조 루프는 먼저 나오는 `의결일자` 를 보고 불일치로 거부해 왔다 (#119, 2026-12-31
/// 스냅샷 ftc 11건·ppc 7건 전건이 이 형태). 허용 범위를 최소로 좁힌다:
///
/// - 타깃은 `ftc`/`ppc` 뿐이다. 다른 위원회(`decc` 등)의 날짜는 정확 일치를 유지한다.
/// - 대체 태그 값이 존재하고 전부 카탈로그 `eff` 와 정확히 같아야 한다(다른 값 혼입 거부).
/// - 버전 신원은 `<결정문일련번호>` 다. 태그가 실제로 존재해 전부 카탈로그와 일치할
///   때만 허용한다(태그 없음·불일치 거부).
/// - 본문에 `의결일자` 값이 있으면 전부 8자리이면서 실제 달력 날짜여야 한다
///   (해석 불가·비달력 값 혼입 거부, INV-06, #122).
///
/// 대체 필드의 정확 일치와 결정문일련번호 일치가 모두 검증 가능한 날짜 근거이므로
/// 출처가 확인되지 않은 캐시(`require_xml_date`)에도 `law` 허용과 달리 이 검사는
/// 그대로 허용한다.
fn committee_alt_date_allowed(
    spec: &TargetSpec,
    top_fields: &HashMap<String, Vec<String>>,
    item: &CatalogItem,
    expected_serial: &str,
    want_ymd: &str,
) -> bool {
    let alt_tag = match spec.dir_name {
        "ftc" => "결정일자",
        "ppc" => "의결연월일",
        _ => return false,
    };
    if !is_valid_ymd8(want_ymd) {
        return false;
    }
    let Some(alt_vals) = top_fields.get(alt_tag).filter(|v| !v.is_empty()) else {
        return false;
    };
    if !alt_vals
        .iter()
        .all(|v| norm_ymd8(v).as_deref() == Some(want_ymd))
    {
        return false;
    }
    let Some(serial_vals) = top_fields
        .get("결정문일련번호")
        .filter(|v| !v.is_empty())
    else {
        return false;
    };
    if !serial_vals
        .iter()
        .all(|v| serial_matches_item(v, expected_serial, item))
    {
        return false;
    }
    if let Some(vals) = top_fields.get("의결일자") {
        if vals
            .iter()
            .any(|v| !norm_ymd8(v).is_some_and(|ymd| is_valid_ymd8(&ymd)))
        {
            return false;
        }
    }
    true
}

/// `ordin` 카탈로그 `eff`(목록 시행일자)와 본문 `<시행일자>` 가 다른 드리프트를
/// 좁게 허용한다 (#119, 2026-12-31 스냅샷 2200181: 목록 20261221 vs 본문 20270101,
/// 자치법규ID·일련번호 일치). 허용 범위를 최소로 좁힌다:
///
/// - 타깃은 `ordin` 뿐이고, 본문 시행일자가 카탈로그 `eff` 보다 **큰**(새 시행일)
///   방향만 허용한다. 본문 < eff 방향은 거부한다(실측은 본문이 새 시행일인 경우뿐).
/// - 두 날짜가 모두 실제 달력 날짜여야 하고 서로 달라야 한다.
/// - 시행일자 값이 하나로 확정되지 않으면(다른 값·해석 불가 값 혼입) 허용하지 않는다.
/// - 버전 신원은 `<자치법규일련번호>`·`<자치법규ID>` 다. 두 태그가 실제로 존재해
///   전부 카탈로그와 일치하고 `item.law_id` 가 비어 있지 않을 때만 허용한다.
/// - `law` 허용과 마찬가지로 출처가 확인되지 않은 캐시(`require_xml_date`)에는
///   적용하지 않는다.
fn ordin_body_date_drift_allowed(
    spec: &TargetSpec,
    top_fields: &HashMap<String, Vec<String>>,
    item: &CatalogItem,
    expected_serial: &str,
    want_ymd: &str,
    body_ymd: &str,
    date_vals: &[String],
) -> bool {
    if spec.dir_name != "ordin"
        || !is_valid_ymd8(want_ymd)
        || !is_valid_ymd8(body_ymd)
        || body_ymd <= want_ymd
    {
        return false;
    }
    if date_vals
        .iter()
        .any(|v| norm_ymd8(v).as_deref() != Some(body_ymd))
    {
        return false;
    }
    let Some(serial_vals) = top_fields
        .get("자치법규일련번호")
        .filter(|v| !v.is_empty())
    else {
        return false;
    };
    if !serial_vals
        .iter()
        .all(|v| serial_matches_item(v, expected_serial, item))
    {
        return false;
    }
    if item.law_id.is_empty() {
        return false;
    }
    let Some(id_vals) = top_fields.get("자치법규ID").filter(|v| !v.is_empty()) else {
        return false;
    };
    id_vals.iter().all(|v| v == &item.law_id)
}

/// `admrul` 카탈로그의 종류(`행정규칙종류`)는 기관명이 붙은 형태(예: 기관명+`훈령`)이고
/// 본문 `<행정규칙종류>` 는 종류만 담아 정확 일치가 성립하지 않는다 (#14).
/// 허용 범위를 최소로 좁힌다:
///
/// - 타깃은 `admrul` 뿐이다. 다른 타깃의 종류(사건번호·안건번호 등)는 정확 일치를 유지한다.
/// - 카탈로그 종류가 본문 종류로 끝나고 그 앞에 기관 접두사가 있어야 한다.
///   다른 종류 본문(카탈로그 `…훈령` vs 본문 `고시`)은 접미사가 아니므로 거부된다.
/// - 버전 신원은 serial/law_id 가 근거다. 본문에 `<행정규칙일련번호>`·`<행정규칙ID>` 가
///   실제로 존재해 전부 카탈로그와 일치할 때만 허용한다. 다른 기관 본문은
///   serial/law_id 불일치로 이미 거부되며, 태그가 없어 대조를 건너뛴 경우도 허용하지 않는다.
/// - 종류 값에 서로 다른 값이 섞여 있으면 허용하지 않는다.
/// - 한계(의도): 접두사가 실제 기관명 형태인지는 검증하지 않는다. 카탈로그 종류의
///   기관 표기가 기관별·시대별로 달라(예: `고용노동부훈령` vs `노동부훈령`) 형태
///   규칙으로 좁히면 유효한 본문을 거부할 수 있다. 그래서 비어 있지 않은 접두사면
///   받아들이며 `노동부훈령`·`부훈령` 같은 임의 접두사도 신원이 일치하면 허용된다.
///   안전성은 접두사 형태가 아니라 `행정규칙일련번호`·`행정규칙ID` 전부 일치와
///   단일 종류 값이 담당한다.
fn admrul_kind_org_prefix_allowed(
    spec: &TargetSpec,
    top_fields: &HashMap<String, Vec<String>>,
    item: &CatalogItem,
    expected_serial: &str,
    want_kind: &str,
    got_kind: &str,
) -> bool {
    // 본문 종류가 한 글자면 우연한 접미사(예: `…훈령` vs `령`)와 구분할 수 없다.
    if spec.dir_name != "admrul" || got_kind.chars().count() < 2 {
        return false;
    }
    let Some(prefix) = want_kind.strip_suffix(got_kind) else {
        return false;
    };
    if prefix.is_empty() {
        return false;
    }
    let Some(serial_vals) = top_fields.get("행정규칙일련번호").filter(|v| !v.is_empty()) else {
        return false;
    };
    if !serial_vals
        .iter()
        .all(|v| serial_matches_item(v, expected_serial, item))
    {
        return false;
    }
    if item.law_id.is_empty() {
        return false;
    }
    let Some(id_vals) = top_fields.get("행정규칙ID").filter(|v| !v.is_empty()) else {
        return false;
    };
    if !id_vals.iter().all(|v| v == &item.law_id) {
        return false;
    }
    let Some(kind_vals) = top_fields.get("행정규칙종류").filter(|v| !v.is_empty()) else {
        return false;
    };
    kind_vals
        .iter()
        .all(|v| norm_ws_stripped(v) == got_kind)
}

/// `ordin` 카탈로그의 종류는 명칭(`조례` 등)이고 본문 `<자치법규종류>` 는
/// 코드(`C0001` 등)라 정확 일치가 성립하지 않는다 (#14, 구 스냅샷 전수 대조에서
/// 아래 대응만 실측됐다). 허용 범위를 최소로 좁힌다:
///
/// - 타깃은 `ordin` 뿐이고, 실측된 코드-명칭 대응표에 있는 쌍만 허용한다.
///   모르는 코드는 거부한다(fail-closed).
/// - serial(`자치법규일련번호`)·law_id(`자치법규ID`) 태그가 실제로 존재해 전부
///   카탈로그와 일치할 때만 허용한다. 다른 자치법규 본문은 신원 불일치로 거부된다.
/// - 종류 값에 서로 다른 값이 섞여 있으면 허용하지 않는다.
fn ordin_kind_code_allowed(
    spec: &TargetSpec,
    top_fields: &HashMap<String, Vec<String>>,
    item: &CatalogItem,
    expected_serial: &str,
    want_kind: &str,
    got_kind: &str,
) -> bool {
    if spec.dir_name != "ordin" {
        return false;
    }
    let mapped = match got_kind {
        "C0001" => "조례",
        "C0002" => "규칙",
        "C0003" => "훈령",
        "C0004" => "예규",
        "C0006" => "기타",
        "C0010" => "고시",
        "C0011" => "의회규칙",
        _ => return false,
    };
    if mapped != want_kind {
        return false;
    }
    let Some(serial_vals) = top_fields.get("자치법규일련번호").filter(|v| !v.is_empty()) else {
        return false;
    };
    if !serial_vals
        .iter()
        .all(|v| serial_matches_item(v, expected_serial, item))
    {
        return false;
    }
    if item.law_id.is_empty() {
        return false;
    }
    let Some(id_vals) = top_fields.get("자치법규ID").filter(|v| !v.is_empty()) else {
        return false;
    };
    if !id_vals.iter().all(|v| v == &item.law_id) {
        return false;
    }
    let Some(kind_vals) = top_fields.get("자치법규종류").filter(|v| !v.is_empty()) else {
        return false;
    };
    kind_vals.iter().all(|v| norm_ws_stripped(v) == got_kind)
}

/// `prec` 카탈로그 사건번호와 본문 `<사건번호>` 의 표기 동등성 (#14).
///
/// 2026-12-31 스냅샷 재수집에서 남은 kind mismatch 48건을 분류하면:
/// 카탈로그가 병합 목록이고 본문이 대표번호인 경우 12건, 본문이 카탈로그
/// 번호에 분리·병합·범위 확장이 붙은 경우 27건, 카탈로그 `>` 접두 오염
/// 1건, 그 밖의 표기 변형(대괄호 분리 목록·`의N`·연도 2/4자리·중해심
/// 표기·`내지` 범위) 6건, 동등성을 확정할 수 없는 경우 2건(카탈로그가
/// 법원명 `대법원`, `92누1` vs `92누3120`)이다. 아래 동등성은 앞의
/// 46건만 허용하고 마지막 2건은 거부한다(거부된 건은 fetcher 의 반복
/// 증거 규칙으로 명시 unavailable 이 된다).
///
/// 허용 근거는 표기 동등성만이 아니다. 호출자
/// ([`prec_case_number_list_allowed`])가 본문 serial 태그의 명시 일치를
/// 함께 요구하므로, 다른 판례 본문은 serial 불일치로 거부된다. 카탈로그
/// 원문(병합 목록 포함)은 catalog.jsonl 에 그대로 남고 본문 XML 도
/// 원문 그대로 보존되므로, 대표번호 본문을 받아도 병합 사건 정보가
/// 침묵 누락되지 않는다.
/// 괄호 깊이 0인 쉼표만으로 나눈다. `(분리,병합)` 주석 안 쉼표는 목록 구분자가 아니다.
fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (idx, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                out.push(&s[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

fn prec_case_number_equivalent(want: &str, got: &str) -> bool {
    if want.is_empty() || got.is_empty() {
        return false;
    }
    // 카탈로그 `>` 접두 오염: 나머지가 사건번호 형태일 때만.
    if let Some(rest) = want.strip_prefix('>') {
        return rest == got
            && is_case_number_like(got)
            && got.chars().any(|c| ('\u{ac00}'..='\u{d7a3}').contains(&c));
    }
    // 중해심 표기: `2008중해심26` vs `중해심제2008-26호`.
    if let Some((year, num)) = parse_junghaesim(want) {
        return got == format!("중해심제{year}-{num}호");
    }
    // 연도 2자리/4자리 표기: `1963도256-1` vs `63도256-1`, `62민공45` vs `1962민공45`.
    if prec_year_variant(want, got) {
        return true;
    }
    // 분리번호 `의N` 표기: `73나555-1` vs `73나555의1`.
    if let Some((base, digits)) = want.rsplit_once('-') {
        if !base.is_empty()
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
            && got == format!("{base}의{digits}")
        {
            return true;
        }
    }
    // 대괄호 분리 목록: `[2009고합109,117(병합),...](분리)` 의 첫 토큰이 대표번호.
    if let Some(inner) = got
        .strip_prefix('[')
        .and_then(|g| g.strip_suffix("](분리)"))
    {
        if !is_case_number_like(want)
            || !want.chars().any(|c| ('\u{ac00}'..='\u{d7a3}').contains(&c))
        {
            return false;
        }
        let tokens = split_top_level_commas(inner);
        return tokens.first() == Some(&want)
            && tokens[1..]
                .iter()
                .all(|tok| prec_expansion_token_ok(tok, false));
    }
    // 카탈로그가 병합 목록이고 본문이 대표번호 하나인 경우.
    if want.contains(',') && !got.contains([',', '(', ')']) {
        let tokens: Vec<&str> = split_top_level_commas(want)
            .into_iter()
            .map(str::trim)
            .collect();
        return tokens.first() == Some(&got)
            && tokens[1..]
                .iter()
                .all(|t| is_case_number_like(strip_case_number_annotations(t)));
    }
    // 본문이 카탈로그 번호에 분리·병합·범위 확장이 붙은 경우.
    if !want.contains([',', '(', ')']) {
        if let Some(suffix) = got.strip_prefix(want) {
            if prec_expansion_suffix_ok(suffix) {
                return true;
            }
        }
    }
    // 기존 규칙: 본문 병합 목록의 첫 토큰(대표번호)이 카탈로그와 일치.
    if !want.contains(['(', ')']) {
        let tokens = split_top_level_commas(got);
        if let Some(first) = tokens.first() {
            return strip_case_number_annotations(first) == want
                && tokens[1..]
                    .iter()
                    .all(|tok| prec_expansion_token_ok(tok, false));
        }
    }
    false
}

/// 사건번호 토큰 형태인지: 숫자로 시작·종료하고 숫자·한글 음절만으로 이뤄진다.
/// `대법원` 같은 법원명이나 빈 토큰은 사건번호가 아니다.
fn is_case_number_like(token: &str) -> bool {
    let mut chars = token.chars();
    match (chars.next(), token.chars().last()) {
        (Some(first), Some(last)) if first.is_ascii_digit() && last.is_ascii_digit() => {}
        _ => return false,
    }
    token
        .chars()
        .all(|c| c.is_ascii_digit() || ('\u{ac00}'..='\u{d7a3}').contains(&c))
}

/// `2008중해심26` 형태를 (연도, 번호)로 나눈다.
fn parse_junghaesim(want: &str) -> Option<(&str, &str)> {
    let (year, num) = want.split_once("중해심")?;
    if year.len() == 4
        && year.bytes().all(|b| b.is_ascii_digit())
        && !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
    {
        Some((year, num))
    } else {
        None
    }
}

/// 한쪽은 4자리 연도(19xx/20xx), 다른 쪽은 같은 끝 2자리 연도이고
/// 나머지가 완전히 같은 경우만 연도 표기 변형으로 본다.
fn prec_year_variant(want: &str, got: &str) -> bool {
    fn split_year(v: &str) -> Option<(usize, &str, &str)> {
        let digits = v.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 || digits == v.len() {
            return None;
        }
        Some((digits, &v[..digits], &v[digits..]))
    }
    let (Some((wd, wy, wr)), Some((gd, gy, gr))) = (split_year(want), split_year(got)) else {
        return false;
    };
    if wr != gr || wr.is_empty() {
        return false;
    }
    let (long, short) = if wd == 4 && gd == 2 {
        (wy, gy)
    } else if gd == 4 && wd == 2 {
        (gy, wy)
    } else {
        return false;
    };
    (long.starts_with("19") || long.starts_with("20")) && &long[2..] == short
}

/// 본문 사건번호가 카탈로그 번호 뒤에 붙인 확장 접미사가 분리·병합·범위
/// 표기인지 판정한다. 숫자만 이어 붙은 경우(`92누1` -> `92누3120`)는
/// 다른 사건번호이므로 거부한다.
fn prec_expansion_suffix_ok(suffix: &str) -> bool {
    if suffix.is_empty() {
        return false;
    }
    let starts_ok = suffix.starts_with("(분리)")
        || suffix.starts_with("(분리,병합)")
        || suffix.starts_with(',')
        || suffix
            .strip_prefix(['-', '~', '∼'])
            .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
        || suffix
            .strip_prefix('의')
            .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
        || suffix
            .strip_prefix("내지")
            .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()));
    if !starts_ok {
        return false;
    }
    // 확장 표기에 쓰이는 문자만 허용한다. 뒤 토큰은 병합 사건번호 전체형
    // (`2013고단306(병합)`)일 수 있어 한글 음절은 허용하되, 영문·공백·
    // 그 밖의 기호가 섞이면 오염으로 거부한다.
    if !suffix.chars().all(|c| {
        c.is_ascii_digit()
            || matches!(c, ',' | '-' | '~' | '∼' | '(' | ')')
            || ('\u{ac00}'..='\u{d7a3}').contains(&c)
    }) {
        return false;
    }
    // 괄호는 순서까지 맞아야 한다. `)분리(` 같은 역순은 오염이다.
    // 토큰 문법도 같은 입력을 거부하지만, 계층 방어로 유지한다.
    let mut depth = 0i32;
    for c in suffix.chars() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    if depth != 0 {
        return false;
    }
    // 빈 토큰은 목록 손상이다. 끝 쉼표 하나만 표기 흔적으로 허용한다
    // (실측 `83고합1053,1166,1208,84고합42,`).
    let mut tokens: Vec<&str> =
        split_top_level_commas(suffix.strip_prefix(',').unwrap_or(suffix));
    if tokens.last() == Some(&"") {
        tokens.pop();
    }
    !tokens.is_empty()
        && tokens.iter().enumerate().all(|(idx, tok)| {
            prec_expansion_token_ok(tok, idx == 0 && !suffix.starts_with(','))
        })
}

/// 확장 접미사의 쉼표 토큰 하나가 분리·병합·범위 표기인지 판정한다.
/// 괄호 주석 뒤에 구분자 없이 한글·숫자가 이어 붙은 토큰
/// (`-1(분리)대법원`, `~3160대법원`)은 표기가 아니라 오염이다.
fn prec_expansion_token_ok(token: &str, allow_standalone_annotation: bool) -> bool {
    if token.is_empty() {
        return false;
    }
    // 주석만으로 된 토큰은 (분리)/(병합) 정확 표기만 허용한다.
    if token.starts_with('(') {
        if matches!(token, "(분리)" | "(병합)" | "(분리,병합)") {
            return allow_standalone_annotation;
        }
        // (분리)번호/(병합)번호 접두 형태는 표기가 아니다.
        if token.starts_with("(분리)") || token.starts_with("(병합)") || token.starts_with("(분리,병합)") {
            return false;
        }
        // (창원)2020나14713(반소) 같은 지역 접두사+사건번호+주석 형태만 허용한다.
        let stripped = strip_case_number_annotations(token);
        return stripped != token && is_case_number_like(stripped);
    }
    // 끝 괄호 주석을 떼되, 주석 뒤에 다른 문자가 붙으면 거부한다.
    let core = if token.ends_with(')') {
        let Some(open) = token.rfind('(') else {
            return false;
        };
        if open + 1 >= token.len() - 1
            || !valid_case_annotation(&token[open + 1..token.len() - 1])
        {
            return false;
        }
        &token[..open]
    } else if token.contains(['(', ')']) {
        return false;
    } else {
        token
    };
    let rest = core
        .strip_prefix("내지")
        .or_else(|| core.strip_prefix(['-', '~', '∼', '의']))
        .unwrap_or(core);
    !rest.is_empty()
        && (rest.bytes().all(|b| b.is_ascii_digit())
            || is_case_number_like(rest)
            || rest.rsplit_once('-').is_some_and(|(base, digits)| {
                // 앞 접두(-/~/의/내지)를 떼어낸 뒤에는 이중 대시를 허용하지 않는다.
                rest.len() == core.len()
                    && is_case_number_like(base)
                    && base.chars().any(|c| ('\u{ac00}'..='\u{d7a3}').contains(&c))
                    && !digits.is_empty()
                    && digits.bytes().all(|b| b.is_ascii_digit())
            }))
}

/// `prec` 사건번호 표기 동등성([`prec_case_number_equivalent`])을
/// serial 신원 명시 일치와 함께만 허용한다 (#14).
///
/// - 타깃은 `prec` 뿐이다. `detc`·`decc` 의 사건번호는 실측 전까지 정확
///   일치를 유지한다.
/// - 버전 신원은 serial 이 근거다. 본문에 `<판례정보일련번호>` 또는
///   `<판례일련번호>` 가 실제로 존재해 전부 카탈로그와 일치할 때만 허용한다.
///   다른 판례 본문은 serial 불일치로 이미 거부되며, 태그가 없어 대조를
///   건너뛴 경우도 허용하지 않는다.
/// - 사건번호 값에 서로 다른 값이 섞여 있으면 허용하지 않는다.
fn prec_case_number_list_allowed(
    spec: &TargetSpec,
    top_fields: &HashMap<String, Vec<String>>,
    item: &CatalogItem,
    expected_serial: &str,
    want_kind: &str,
    got_kind: &str,
) -> bool {
    if spec.dir_name != "prec" || !prec_case_number_equivalent(want_kind, got_kind) {
        return false;
    }
    let mut saw_serial = false;
    for stag in ["판례정보일련번호", "판례일련번호"] {
        if let Some(vals) = top_fields.get(stag).filter(|v| !v.is_empty()) {
            saw_serial = true;
            if !vals
                .iter()
                .all(|v| serial_matches_item(v, expected_serial, item))
            {
                return false;
            }
        }
    }
    // 본문 신원 태그 검사가 앞단에서 이미 거부하지만, 직접 호출 경로를
    // 막는 계층 방어로 유지한다.
    if !saw_serial {
        return false;
    }
    let Some(kind_vals) = top_fields.get("사건번호").filter(|v| !v.is_empty()) else {
        return false;
    };
    kind_vals
        .iter()
        .all(|v| norm_ws_stripped(v) == got_kind)
}

/// 사건번호 토큰에서 지원 괄호 접두사(`(창원)2025나10559`) 하나와 뒤쪽 괄호
/// 주석(`2025나55476(본소)`, `2011고합165-1(분리)`)을 떼어 대표 사건번호만
/// 남긴다. 괄호가 짝이 맞지 않거나 안이 비면 원문을 그대로 돌려줘 정확
/// 일치에 실패하게 한다(fail-closed).
/// 괄호 주석 내용이 실측된 표기인지 판정한다. 2026-12-31 스냅샷 prec
/// 재수집에서 확인된 주석 어휘와 사건번호형 주석(`91도307`)만 허용한다.
fn valid_case_annotation(inner: &str) -> bool {
    if matches!(
        inner,
        "분리" | "병합" | "각병합" | "본소" | "반소" | "참가" | "독립당사자참가의소"
            | "반심판" | "반심" | "본심판" | "공동소송참가" | "본심" | "중간확인의소"
            | "독립당사자참가" | "반소병합" | "당사자참가" | "병합심판" | "재반소"
            | "병합반소" | "승계참가" | "잔부판결" | "참가에대한반소" | "일부"
            | "분리,병합" | "반송" | "독립당사자참여" | "원고의반소" | "부대항소"
    ) {
        return true;
    }
    if is_case_number_like(inner)
        && inner.bytes().take_while(|b| b.is_ascii_digit()).count() >= 2
        && inner.chars().any(|c| ('\u{ac00}'..='\u{d7a3}').contains(&c))
    {
        return true;
    }
    // 주1·반소134 같은 한글+숫자 주석.
    let split = inner
        .char_indices()
        .find(|(_, c)| c.is_ascii_digit())
        .map(|(idx, _)| idx);
    match split {
        Some(idx) if idx > 0 => {
            matches!(&inner[..idx], "주" | "반소")
                && inner[idx..].bytes().all(|b| b.is_ascii_digit())
        }
        _ => false,
    }
}

fn strip_case_number_annotations(token: &str) -> &str {
    let mut s = token;
    if let Some(rest) = s.strip_prefix('(') {
        if let Some(end) = rest.find(')') {
            // 접두사는 (창원) 같은 법원 소재 지역명만 허용한다.
            let prefix = &rest[..end];
            let prefix_ok = matches!(
                prefix,
                "서울" | "서울중앙" | "서울동부" | "서울서부" | "서울남부" | "서울북부"
                    | "부산" | "부산동부" | "부산서부" | "대구" | "대구서부" | "인천"
                    | "광주" | "대전" | "울산" | "세종"
                    | "제주" | "창원" | "의정부" | "수원"
                    | "성남" | "안양" | "부천" | "평택" | "안산" | "고양" | "남양주"
                   
                    | "춘천" | "강릉" | "원주" | "속초" | "영월" | "청주" | "충주" | "제천"
                    | "천안" | "공주" | "논산" | "서산" | "홍성" | "전주" | "군산"
                    | "정읍" | "남원" | "목포" | "순천" | "해남" | "포항" | "경주"
                    | "김해" | "진주" | "통영" | "밀양" | "거창" | "여주" | "영동"
                    | "안동" | "김천" | "상주" | "의성" | "영덕" | "마산" | "장흥" | "인천북부"
            );
            if !prefix_ok {
                return token;
            }
            s = &rest[end + 1..];
        }
    }
    // 뒤쪽 주석은 하나만 떼어낸다. (분리)(병합)처럼 겹친 주석은 표기가 아니다.
    if s.ends_with(')') {
        if let Some(open) = s.rfind('(') {
            if open + 1 < s.len() - 1 && valid_case_annotation(&s[open + 1..s.len() - 1]) {
                s = &s[..open];
            } else {
                return token;
            }
        }
    }
    s
}

fn body_kind_tags(spec: &TargetSpec) -> &'static [&'static str] {
    match spec.dir_name {
        "law" | "eflaw_current" | "eflaw_upcoming" | "eflaw_history" => &["법종구분", "법령구분명"],
        "ordin" => &["자치법규종류"],
        "admrul" => &["행정규칙종류"],
        "prec" | "detc" | "decc" => &["사건번호"],
        "expc" => &["안건번호"],
        d if d.ends_with("CgmExpc") => &["안건번호"],
        d if d.ends_with("SpecialDecc") => &["청구번호", "재결번호", "사건번호"],
        _ => &[],
    }
}

fn body_date_tags(spec: &TargetSpec) -> &'static [&'static str] {
    match spec.dir_name {
        "law" | "eflaw_current" | "eflaw_upcoming" | "eflaw_history" | "ordin" | "admrul"
        | "school" | "public" | "pi" => &["시행일자"],
        "trty" => &["발효일자"],
        "prec" => &["선고일자"],
        "detc" => &["종국일자"],
        "expc" => &["해석일자", "회신일자"],
        "baiPvcs" => &["회답일자", "회신일자"],
        "decc" => &["의결일자"],
        "acr" => &["의결일", "의결일자"],
        "ppc" => &["의결일자", "의결연월일"],
        "ftc" => &["의결일자", "결정일자"],
        "nlrc" => &["등록일", "의결일자"],
        "ecc" | "eiac" | "fsc" | "iaciac" | "kcc" | "nhrck" | "sfc" => &["의결일자"],
        d if d.ends_with("CgmExpc") => &["해석일자", "회신일자"],
        d if d.ends_with("SpecialDecc") => &["의결일자"],
        _ => &[],
    }
}

/// 본문에서 시행일자를 대조할 태그가 있는 타깃인지. 없으면 `eff` 가 바뀌어도 본문만으로는
/// 변경을 알 수 없으므로 카탈로그로 검증되지 않은 캐시는 믿지 않는다 (#767).
#[allow(dead_code)]
pub fn body_has_date_tag(spec: &TargetSpec) -> bool {
    !body_date_tags(spec).is_empty()
}

fn serial_matches_item(got: &str, expected_serial: &str, item: &CatalogItem) -> bool {
    got == expected_serial
        || got == item.serial
        || expected_serial
            .split(',')
            .any(|p| !p.trim().is_empty() && p.trim() == got)
}

fn law_id_matches_item(got: &str, expected_serial: &str, item: &CatalogItem) -> bool {
    if !item.law_id.is_empty() {
        got == item.law_id
    } else {
        serial_matches_item(got, expected_serial, item)
    }
}

fn body_serial_tags(spec: &TargetSpec) -> &'static [&'static str] {
    match spec.dir_name {
        "oldAndNew" | "admrulOldAndNew" => &["신구법일련번호"],
        "thdCmp_cite" | "thdCmp_deleg" => &["삼단비교일련번호"],
        _ => &[
            "법령일련번호",
            "행정규칙일련번호",
            "자치법규일련번호",
            "판례정보일련번호",
            "판례일련번호",
            "헌재결정례일련번호",
            "법령해석례일련번호",
            "법령해석일련번호",
            "행정심판례일련번호",
            "행정심판재결례일련번호",
            "특별행정심판재결례일련번호",
            "결정문일련번호",
            "감사원사전컨설팅의견서일련번호",
            "조약일련번호",
            "법령용어일련번호",
            "법령용어ID",
            "신구법일련번호",
            "삼단비교일련번호",
        ],
    }
}

/// `&` 로 시작하는 유효한 XML 엔티티/문자 참조의 길이(바이트). 유효하지 않으면 `None`.
fn entity_ref_len(bytes: &[u8]) -> Option<usize> {
    debug_assert_eq!(bytes.first(), Some(&b'&'));
    for name in [
        &b"&amp;"[..],
        &b"&lt;"[..],
        &b"&gt;"[..],
        &b"&quot;"[..],
        &b"&apos;"[..],
    ] {
        if bytes.starts_with(name) {
            return Some(name.len());
        }
    }
    let rest = bytes.strip_prefix(b"&#")?;
    if let Some(hex) = rest.strip_prefix(b"x").or_else(|| rest.strip_prefix(b"X")) {
        let digits = hex.iter().take_while(|b| b.is_ascii_hexdigit()).count();
        return (digits > 0 && hex.get(digits) == Some(&b';')).then_some(3 + digits + 1);
    }
    let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    (digits > 0 && rest.get(digits) == Some(&b';')).then_some(2 + digits + 1)
}

fn find_seq(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if from >= hay.len() || needle.is_empty() {
        return None;
    }
    hay[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// `<` 로 시작하는 태그(또는 종료 태그)의 끝 다음 위치. 따옴표 안의 `>` 는 태그 끝이 아니다.
fn tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut quote: Option<u8> = None;
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    return Some(i + 1);
                } else if b == b'<' {
                    // 정상 태그가 끊긴 경우: 다음 `<` 전까지를 태그로 본다.
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

/// XML 텍스트 구간의 bare `&`(유효한 엔티티 참조가 아닌 것)만 `&amp;` 로 바꾼다 (#119).
/// CDATA 구간·주석·처리 명령(PI)·태그(속성 포함) 안은 원문 그대로 둔다.
/// 바꾼 것이 없으면 `None`.
fn escape_bare_ampersands(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len() + 16);
    let mut changed = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'<' {
            let end = if bytes[i..].starts_with(b"<!--") {
                find_seq(bytes, i + 4, b"-->").map(|p| p + 3)
            } else if bytes[i..].starts_with(b"<![CDATA[") {
                find_seq(bytes, i + 9, b"]]>").map(|p| p + 3)
            } else if bytes[i..].starts_with(b"<?") {
                find_seq(bytes, i + 2, b"?>").map(|p| p + 2)
            } else if bytes[i..].starts_with(b"<!") {
                find_seq(bytes, i + 2, b">").map(|p| p + 1)
            } else {
                tag_end(bytes, i)
            };
            let end = end.unwrap_or(bytes.len()).max(i + 1);
            out.extend_from_slice(&bytes[i..end]);
            i = end;
            continue;
        }
        if b == b'&' {
            if let Some(len) = entity_ref_len(&bytes[i..]) {
                out.extend_from_slice(&bytes[i..i + len]);
                i += len;
            } else {
                out.extend_from_slice(b"&amp;");
                changed = true;
                i += 1;
            }
            continue;
        }
        out.push(b);
        i += 1;
    }
    changed.then_some(out)
}

/// `baiPvcs` 본문 ill-formed 의 원인인 텍스트 구간 bare `&`(예: `R&D`)만 이스케이프해
/// 다시 검증한다 (#119). `spec` 이 `baiPvcs` 가 아니면 `None`.
/// 이스케이프본이 `validate_body_xml(..., check_meta=true)` 에서 `Valid` 일 때만
/// (신원·날짜·종류 전건 대조 통과가 조건) 수리본을 돌려준다.
pub fn repair_bai_pvcs_body(
    bytes: &[u8],
    spec: &TargetSpec,
    item: &CatalogItem,
    expected_serial: &str,
) -> Option<Vec<u8>> {
    if spec.dir_name != "baiPvcs" {
        return None;
    }
    let repaired = escape_bare_ampersands(bytes)?;
    (validate_body_xml(&repaired, spec, item, expected_serial, true) == XmlVerdict::Valid)
        .then_some(repaired)
}

/// 본문 XML 이 오류 페이로드나 목록 응답이 아닌 실제 본문 구조를 갖추고 있으며,
/// 목록 항목(`CatalogItem`)의 신원(serial/law_id, `check_meta` 시 종류·시행/선고일)과 일치하는지 검증한다 (#588, #767).
pub fn validate_body_xml(
    bytes: &[u8],
    spec: &TargetSpec,
    item: &CatalogItem,
    expected_serial: &str,
    check_meta: bool,
) -> XmlVerdict {
    validate_body_xml_with_date_policy(bytes, spec, item, expected_serial, check_meta, false)
}

/// `require_xml_date` 가 참이고 `item.eff` 가 비어 있지 않으면, 본문 XML 안에 실제로 일치하는
/// 날짜 태그가 존재해야만 통과시킨다(카탈로그로 `eff` 불변이 확인되지 않은 캐시 검증용, #767).
/// 거짓일 때(방금 받은 본문·카탈로그로 `eff` 불변이 확인된 재사용)만 `law` 타깃의
/// 본문 시행일자가 카탈로그 `eff` 보다 과거인 경우를 좁은 조건으로 허용한다
/// (`law_body_date_differs_from_catalog_eff_allowed` 참조, #14).
pub fn validate_body_xml_with_date_policy(
    bytes: &[u8],
    spec: &TargetSpec,
    item: &CatalogItem,
    expected_serial: &str,
    check_meta: bool,
    require_xml_date: bool,
) -> XmlVerdict {
    match validate_xml(bytes) {
        XmlVerdict::Valid => {}
        other => return other,
    }
    let trimmed = trim_xml_prefix(bytes);
    let mut reader = Reader::from_reader(trimmed);
    reader.config_mut().trim_text(false);

    let mut buf = Vec::new();
    let mut root_tag = String::new();
    // (태그명, 4KiB 상한 텍스트 표본, 비공백 텍스트 존재 여부) (#767)
    let mut stack: Vec<(String, String, bool)> = Vec::new();
    let mut top_fields: HashMap<String, Vec<String>> = HashMap::new();
    let mut saw_domain_tag = false;
    let mut saw_list_counter = false;

    const DOMAIN_TAGS: &[&str] = &[
        "기본정보",
        "자치법규기본정보",
        "행정규칙기본정보",
        "조약기본정보",
        "구조문_기본정보",
        "신조문_기본정보",
        "법령정보",
        "위임조문정보",
        "관련삼단비교목록",
        "기준법령목록",
        "기준법령ID",
        "InfSection",
        "JoSection",
        "joCts",
        "lsId",
        "조문",
        "조문단위",
        "조문내용",
        "부칙",
        "별표",
        "별표단위",
        "판례정보일련번호",
        "판례내용",
        "판결요지",
        "판시사항",
        "헌재결정례일련번호",
        "전문",
        "결정요지",
        "법령해석례일련번호",
        "법령해석일련번호",
        "회답",
        "질의요지",
        "행정심판례일련번호",
        "행정심판재결례일련번호",
        "특별행정심판재결례일련번호",
        "결정문일련번호",
        "감사원사전컨설팅의견서일련번호",
        "주문",
        "재결요지",
        "조치내용",
        "종합의견",
        "검토결과",
        "판정요지",
        "판단",
        "법령용어일련번호",
        "법령용어ID",
        "법령용어명",
        "법령용어정의",
        "법령용어내용",
        "용어정의",
        "용어명",
        "일상용어명",
        "조약일련번호",
        "조약내용",
        "이유",
        "요지",
        "개요",
        "시정권고사항",
        "쟁점",
        "판단요지",
        "주문요지",
        "판정사항",
        "내용",
    ];

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name().as_ref().to_owned();
                let depth = stack.len();
                if depth == 0 {
                    root_tag = name.clone();
                } else if depth == 1 && (name == "totalCnt" || name == "검색결과개수") {
                    saw_list_counter = true;
                }
                stack.push((name, String::new(), false));
            }
            Ok(Event::Empty(_)) => {
                // 비어 있는 자가 종료 태그(<판례내용/> 등)는 본문 도메인 내용으로 인정하지 않는다 (#588).
            }
            Ok(Event::Text(e)) => {
                let t: &str = e.as_ref();
                if let Some(top) = stack.last_mut() {
                    if !t.trim().is_empty() {
                        top.2 = true;
                    }
                    push_capped(&mut top.1, t, MAX_STATUS_TEXT_BYTES);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if let Ok(t) = resolve_general_ref(&r) {
                    if let Some(top) = stack.last_mut() {
                        if !t.trim().is_empty() {
                            top.2 = true;
                        }
                        push_capped(&mut top.1, &t, MAX_STATUS_TEXT_BYTES);
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if let Some(top) = stack.last_mut() {
                    let s: &str = e.as_ref();
                    if !s.trim().is_empty() {
                        top.2 = true;
                    }
                    push_capped(&mut top.1, s, MAX_STATUS_TEXT_BYTES);
                }
            }
            Ok(Event::End(_)) => {
                let Some((tname, ttext, has_non_ws)) = stack.pop() else {
                    return XmlVerdict::Invalid("unexpected closing tag".to_string());
                };
                let closed_depth = stack.len();
                if has_non_ws {
                    if DOMAIN_TAGS.contains(&tname.as_str()) {
                        saw_domain_tag = true;
                    }
                    if (1..=3).contains(&closed_depth) {
                        let val = ttext.trim().to_string();
                        if !val.is_empty() {
                            let vals = top_fields.entry(tname).or_default();
                            if !vals.contains(&val) {
                                vals.push(val);
                            }
                        }
                    }
                }
                if closed_depth >= 1 {
                    if let Some(parent) = stack.last_mut() {
                        parent.2 |= has_non_ws;
                        push_capped(&mut parent.1, &ttext, MAX_STATUS_TEXT_BYTES);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return XmlVerdict::Invalid(format!("XML parse error: {e}")),
            _ => {}
        }
        buf.clear();
    }

    let is_derived_rel_search = matches!(
        spec.dir_name,
        "lsRlt" | "lstrmRlt" | "lstrmRltJo" | "dlytrmRlt"
    );
    if !is_derived_rel_search && (root_tag.ends_with("Search") || saw_list_counter) {
        return XmlVerdict::ApiError(format!("received list XML <{root_tag}> instead of body XML"));
    }

    if is_derived_rel_search {
        if let Some(tg) = top_fields.get("target").and_then(|v| v.first()) {
            if !tg.eq_ignore_ascii_case(spec.api_target) {
                return XmlVerdict::ApiError(format!(
                    "derived body target mismatch: expected '{}', got '{tg}'",
                    spec.api_target
                ));
            }
        }
        let cnt_opt = top_fields
            .get("검색결과개수")
            .or_else(|| top_fields.get("totalCnt"))
            .and_then(|v| v.first());
        if let Some(cnt_str) = cnt_opt {
            match cnt_str.parse::<usize>() {
                Ok(0) => return XmlVerdict::Valid,
                Ok(_) => {}
                Err(_) => {
                    return XmlVerdict::ApiError(format!(
                        "invalid derived body counter in <{root_tag}>: '{cnt_str}'"
                    ));
                }
            }
        }
    }

    if !saw_domain_tag {
        return XmlVerdict::ApiError(format!(
            "unrecognized body XML <{root_tag}> without non-empty domain content elements"
        ));
    }

    // 0. 타깃별 필수 신원(ID/일련번호) 태그 존재 여부 강제 (#588)
    let req_id_tags = required_body_identity_tags(spec);
    if !req_id_tags.is_empty()
        && !req_id_tags
            .iter()
            .any(|t| top_fields.get(*t).is_some_and(|v| !v.is_empty()))
    {
        return XmlVerdict::ApiError(format!(
            "missing required identity tag {:?} in body XML <{root_tag}>",
            req_id_tags
        ));
    }

    // 0.5 `lsStmd` 빈 placeholder 본문(serial 0 + 빈 법령명)은 상류가 실제 법령 본문을
    // 만들지 못한 결정적 결함이다 (#119). 대조와 분류가 필요 없이 패턴 자체가
    // 결정적이므로 반복 증거 없이 Unavailable 로 돌려 unavailable.jsonl 에 남긴다.
    // 이름이 있는 serial 0 이나 다른 타깃의 serial 0 은 아래 기존 serial 대조가 거부한다.
    if spec.dir_name == "lsStmd"
        && top_fields
            .get("법령일련번호")
            .is_some_and(|vals| vals.len() == 1 && vals[0] == "0")
        && !top_fields.contains_key("법령명")
        && !top_fields.contains_key("법령명_한글")
    {
        return XmlVerdict::Unavailable(format!(
            "[lsstmd_placeholder] empty placeholder body (serial 0, empty name) for catalog serial '{expected_serial}'"
        ));
    }

    // 1. 본문 일련번호(serial) 대조 — `law_id` 와 섞어 인정하지 않는다 (#767).
    if spec.dir_name != "lsDelegated" {
        for &stag in body_serial_tags(spec) {
            if let Some(vals) = top_fields.get(stag).filter(|v| !v.is_empty()) {
                // 값 목록 중 하나만 맞아도 통과하면 주 일련번호가 틀려도 숨는다 (#767).
                if !serial_matches_item(&vals[0], expected_serial, item) {
                    return XmlVerdict::ApiError(format!(
                        "body serial mismatch on <{stag}>: expected '{expected_serial}', got '{}'",
                        vals[0]
                    ));
                }
                break;
            }
        }
    }

    // 2. 법령ID / lsId / 행정규칙ID / 자치법규ID / 기준법령ID 대조
    if !item.law_id.is_empty() && !matches!(spec.dir_name, "oldAndNew" | "admrulOldAndNew") {
        if spec.dir_name == "thdCmp_cite" {
            let mut cite_primaries = Vec::new();
            for &t in &["법령ID", "시행령ID", "시행규칙ID"] {
                if let Some(first) = top_fields.get(t).and_then(|vs| vs.first()) {
                    cite_primaries.push(first.as_str());
                }
            }
            if !cite_primaries.is_empty()
                && !cite_primaries
                    .iter()
                    .any(|got| law_id_matches_item(got, expected_serial, item))
            {
                return XmlVerdict::ApiError(format!(
                    "body law_id mismatch on thdCmp_cite: expected '{}', got '{}'",
                    item.law_id, cite_primaries[0]
                ));
            }
        } else {
            for &idtag in &["법령ID", "lsId", "행정규칙ID", "자치법규ID", "기준법령ID"] {
                if let Some(vals) = top_fields.get(idtag).filter(|v| !v.is_empty()) {
                    if !law_id_matches_item(&vals[0], expected_serial, item) {
                        return XmlVerdict::ApiError(format!(
                            "body law_id mismatch on <{idtag}>: expected '{}', got '{}'",
                            item.law_id, vals[0]
                        ));
                    }
                    break;
                }
            }
        }
    }

    if check_meta {
        // 3. 종류(법종구분/행정규칙종류/자치법규종류/사건번호/안건번호) 대조
        let want_kind = norm_ws_stripped(&item.kind);
        if !want_kind.is_empty() {
            let body_kind_tags: &[&str] = body_kind_tags(spec);
            // 첫 번째 종류 값만 신뢰한다. 다른 값 하나가 우연히 맞아도 통과하지 않는다 (#767).
            let present_kind = body_kind_tags.iter().find_map(|kt| {
                top_fields.get(*kt).and_then(|vals| {
                    vals.iter()
                        .map(|v| norm_ws_stripped(v))
                        .find(|nv| !nv.is_empty())
                        .map(|nv| (*kt, nv))
                })
            });
            if let Some((kt, got)) = present_kind {
                // admrul 종류의 기관 접두사와 ordin 종류 코드는 serial/law_id
                // 신원 일치를 전제로만 정규화해 허용한다 (#14). prec 병합사건
                // 사건번호 목록도 serial 신원 일치를 전제로만 허용한다.
                if got != want_kind
                    && !admrul_kind_org_prefix_allowed(
                        spec,
                        &top_fields,
                        item,
                        expected_serial,
                        &want_kind,
                        &got,
                    )
                    && !ordin_kind_code_allowed(
                        spec,
                        &top_fields,
                        item,
                        expected_serial,
                        &want_kind,
                        &got,
                    )
                    && !prec_case_number_list_allowed(
                        spec,
                        &top_fields,
                        item,
                        expected_serial,
                        &want_kind,
                        &got,
                    )
                {
                    return XmlVerdict::ApiError(format!(
                        "body kind mismatch on <{kt}>: expected '{}', got '{got}'",
                        item.kind
                    ));
                }
            }
        }

        // 4. 시행일자 / 선고·종국·해석·의결일자 대조
        if !item.eff.is_empty() {
            let mut matched_xml_date = false;
            if let Some(want_ymd) = norm_ymd8(&item.eff) {
                let body_date_tags: &[&str] = body_date_tags(spec);
                for &dt in body_date_tags {
                    if let Some(vals) = top_fields.get(dt) {
                        let ymds: Vec<String> = vals.iter().filter_map(|s| norm_ymd8(s)).collect();
                        if !ymds.is_empty() {
                            // 날짜 값 목록의 첫 값(주 값)만 대조한다 (#767).
                            if ymds[0] != want_ymd {
                                // `law` 카탈로그 eff 는 시행예정 포함 최신 시행일자라
                                // 현행 본문 시행일자가 과거일 수 있다. 출처 미확인
                                // 캐시(require_xml_date)에는 허용하지 않는다 (#14).
                                if prec_dangi_date_allowed(
                                    spec,
                                    &top_fields,
                                    item,
                                    expected_serial,
                                    &want_ymd,
                                    &ymds[0],
                                    vals,
                                )
                                // ftc/ppc: 목록 eff 는 대체 날짜 필드(결정일자/의결연월일)와
                                // 일치하고 본문 의결일자는 다른 날짜일 수 있다. 대체 필드 정확
                                // 일치와 결정문일련번호 일치가 검증 가능한 날짜 근거이므로
                                // 출처 미확인 캐시(require_xml_date)에도 허용한다 (#119).
                                || committee_alt_date_allowed(
                                    spec,
                                    &top_fields,
                                    item,
                                    expected_serial,
                                    &want_ymd,
                                )
                                || (!require_xml_date
                                    && (law_body_date_differs_from_catalog_eff_allowed(
                                        spec,
                                        &top_fields,
                                        item,
                                        expected_serial,
                                        &want_ymd,
                                        &ymds[0],
                                        vals,
                                    ) || ordin_body_date_drift_allowed(
                                        spec,
                                        &top_fields,
                                        item,
                                        expected_serial,
                                        &want_ymd,
                                        &ymds[0],
                                        vals,
                                    )))
                                {
                                    matched_xml_date = true;
                                    break;
                                }
                                return XmlVerdict::ApiError(format!(
                                    "body date mismatch on <{dt}>: expected '{want_ymd}', got '{}'",
                                    ymds[0]
                                ));
                            }
                            matched_xml_date = true;
                            break;
                        }
                    }
                }
            }
            if require_xml_date && !matched_xml_date {
                return XmlVerdict::ApiError(format!(
                    "body XML lacks verifiable date tag for eff '{}'",
                    item.eff
                ));
            }
        }
    }

    XmlVerdict::Valid
}

/// Extracts a query parameter value from a relative or absolute URL string.
pub fn extract_url_param(raw_url: &str, key: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Url::parse(trimmed).ok()?
    } else if trimmed.starts_with('/') {
        Url::parse(&format!("http://www.law.go.kr{trimmed}")).ok()?
    } else if trimmed.contains('?') {
        Url::parse(&format!("http://www.law.go.kr/{trimmed}")).ok()?
    } else {
        Url::parse(&format!("http://www.law.go.kr/?{trimmed}")).ok()?
    };
    parsed
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn first_nonempty(fields: &HashMap<String, String>, tags: &[&str]) -> String {
    for &t in tags {
        if let Some(v) = fields.get(t) {
            let tv = v.trim();
            if !tv.is_empty() {
                return tv.to_string();
            }
        }
    }
    String::new()
}

// 경로 조립은 fsutil 한 곳에서만 구현한다 (#767). 단독 NTS CLI 도 같은 검사를 쓴다.
#[allow(unused_imports)]
pub use crate::fsutil::{is_safe_serial, safe_body_path};

fn sanitize_serial_part(s: &str) -> String {
    s.trim()
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .collect()
}

fn compute_serial_and_body_id(
    fields: &HashMap<String, String>,
    spec: SerialSpec,
) -> (String, Option<String>) {
    match spec {
        SerialSpec::Tag(t) => (
            fields.get(t).map(|s| s.trim().to_string()).unwrap_or_default(),
            None,
        ),
        SerialSpec::TagWithEff { tag, eff_tag } => {
            let primary = fields.get(tag).map(|s| s.trim()).unwrap_or("");
            if primary.is_empty() {
                return (String::new(), None);
            }
            let eff = fields
                .get(eff_tag)
                .map(|s| sanitize_serial_part(s))
                .unwrap_or_default();
            if eff.is_empty() {
                (primary.to_string(), None)
            } else {
                (format!("{primary}_{eff}"), Some(primary.to_string()))
            }
        }
        SerialSpec::Composite(tags) => {
            let mut parts = Vec::with_capacity(tags.len());
            for (idx, &t) in tags.iter().enumerate() {
                let v = fields.get(t).map(|s| sanitize_serial_part(s)).unwrap_or_default();
                if v.is_empty() {
                    if idx == 0 {
                        return (String::new(), None);
                    }
                    continue;
                }
                parts.push(v);
            }
            (parts.join("_"), None)
        }
        SerialSpec::UrlParam { tag, param } => (
            fields
                .get(tag)
                .and_then(|u| extract_url_param(u, param))
                .unwrap_or_default(),
            None,
        ),
    }
}

/// 목록 페이지의 머리 정보와 항목. 루트 태그·`<target>` 도 함께 돌려주어 타깃 대조에 쓴다 (#767).
struct ListPage {
    total_cnt: Option<usize>,
    page_no: Option<usize>,
    target: Option<String>,
    root: String,
    items: Vec<CatalogItem>,
}

/// Parses a single `lawSearch.do` list page XML into `(total_count, items)`.
/// Uses streaming `quick-xml` events so raw XML bytes can be dropped immediately.
#[allow(dead_code)]
pub fn parse_list_page(bytes: &[u8], spec: &TargetSpec) -> Result<(Option<usize>, Vec<CatalogItem>)> {
    let page = parse_list_page_with_meta(bytes, spec)?;
    Ok((page.total_cnt, page.items))
}

pub(crate) fn parse_list_page_checked(
    bytes: &[u8],
    spec: &TargetSpec,
    expected_page: usize,
) -> Result<(usize, Vec<CatalogItem>)> {
    let page = parse_list_page_with_meta(bytes, spec)?;
    // 본문 XML(예: `<PrecService>`, `<법령>`, `<행정규칙>`)을 목록 페이지 자리에 놓으면 거부 (#767).
    if page.root.ends_with("Service")
        || matches!(
            page.root.as_str(),
            "법령" | "행정규칙" | "자치법규" | "조약" | "신구법" | "삼단비교"
        )
    {
        return Err(anyhow!(
            "{} list page {expected_page} looks like body XML <{}>, not a list page",
            spec.dir_name,
            page.root
        ));
    }
    let total_cnt = page.total_cnt.ok_or_else(|| {
        anyhow!(
            "{} list page {expected_page} missing <totalCnt>/<검색결과개수>",
            spec.dir_name
        )
    })?;
    if let Some(got_pg) = page.page_no {
        if got_pg != expected_page {
            return Err(anyhow!(
                "{} list page mismatch: requested page {expected_page}, got <page>{got_pg}</page>",
                spec.dir_name
            ));
        }
    }
    // 다른 타깃의 목록 페이지를 복사해 넣으면 `<target>` 이 어긋난다 (#767).
    if let Some(tg) = page.target.as_deref() {
        if !tg.eq_ignore_ascii_case(spec.api_target) {
            return Err(anyhow!(
                "{} list page {expected_page} target mismatch: expected '{}', got <target>{tg}</target>",
                spec.dir_name,
                spec.api_target
            ));
        }
    }
    Ok((total_cnt, page.items))
}

fn parse_list_page_with_meta(bytes: &[u8], spec: &TargetSpec) -> Result<ListPage> {
    let trimmed = trim_xml_prefix(bytes);
    let mut reader = Reader::from_reader(trimmed);
    reader.config_mut().trim_text(false);

    let mut buf = Vec::new();
    let mut total_cnt: Option<usize> = None;
    let mut page_no: Option<usize> = None;
    let mut target: Option<String> = None;
    let mut root = String::new();
    let mut items = Vec::new();

    let mut depth: usize = 0;
    let mut root_count: usize = 0;
    let mut in_total_tag = false;
    let mut total_text = String::new();
    let mut total_seen = 0usize;
    let mut in_page_tag = false;
    let mut page_text = String::new();
    let mut page_seen = 0usize;
    let mut in_target_tag = false;
    let mut target_text = String::new();
    let mut target_seen = 0usize;

    let mut in_item = false;
    let mut item_depth: usize = 0;
    let mut current_fields: HashMap<String, String> = HashMap::new();
    let mut active_field: Option<String> = None;
    let mut active_text = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                check_attributes(&e).map_err(|msg| anyhow!("{msg}"))?;
                let tag = e.name().as_ref().to_owned();
                if depth == 0 {
                    root_count += 1;
                    if root_count > 1 {
                        return Err(anyhow!("multiple XML root elements in {} list XML", spec.dir_name));
                    }
                    root = tag.clone();
                } else if depth == 1 && !in_item {
                    if tag == "totalCnt" || tag == "검색결과개수" {
                        total_seen += 1;
                        if total_seen > 1 {
                            return Err(anyhow!(
                                "duplicate <{tag}> in {} list XML",
                                spec.dir_name
                            ));
                        }
                        in_total_tag = true;
                        total_text.clear();
                    } else if tag == "page" {
                        page_seen += 1;
                        if page_seen > 1 {
                            return Err(anyhow!("duplicate <page> in {} list XML", spec.dir_name));
                        }
                        in_page_tag = true;
                        page_text.clear();
                    } else if tag == "target" {
                        target_seen += 1;
                        if target_seen > 1 {
                            return Err(anyhow!("duplicate <target> in {} list XML", spec.dir_name));
                        }
                        in_target_tag = true;
                        target_text.clear();
                    } else if tag == spec.item_tag {
                        in_item = true;
                        item_depth = depth;
                        current_fields.clear();
                    }
                } else if in_item && depth == item_depth + 1 {
                    active_field = Some(tag);
                    active_text.clear();
                }
                depth += 1;
            }
            Ok(Event::Empty(e)) => {
                check_attributes(&e).map_err(|msg| anyhow!("{msg}"))?;
                let tag = e.name().as_ref().to_owned();
                if depth == 0 {
                    root_count += 1;
                    if root_count > 1 {
                        return Err(anyhow!("multiple XML root elements in {} list XML", spec.dir_name));
                    }
                    root = tag.clone();
                }
                if depth == 1 && !in_item {
                    if tag == "totalCnt" || tag == "검색결과개수" {
                        return Err(anyhow!("empty <{tag}/> in {} list XML", spec.dir_name));
                    }
                    if tag == "target" {
                        target_seen += 1;
                        if target_seen > 1 {
                            return Err(anyhow!("duplicate <target> in {} list XML", spec.dir_name));
                        }
                    }
                }
                if in_item && depth == item_depth + 1 {
                    if current_fields.get(tag.as_str()).is_some_and(|v| !v.is_empty()) {
                        // 같은 필드가 두 번 나오면 어느 것이 참인지 알 수 없다 (#767).
                        return Err(anyhow!(
                            "duplicate <{tag}> in an item of {} list XML",
                            spec.dir_name
                        ));
                    }
                    current_fields.entry(tag).or_default();
                }
            }
            Ok(Event::Text(e)) => {
                let text: &str = e.as_ref();
                if in_total_tag && depth >= 2 {
                    total_text.push_str(text);
                } else if in_page_tag && depth >= 2 {
                    page_text.push_str(text);
                } else if in_target_tag && depth >= 2 {
                    target_text.push_str(text);
                } else if in_item && active_field.is_some() && depth >= item_depth + 2 {
                    active_text.push_str(text);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                let text = resolve_general_ref(&r).map_err(|err| anyhow!("XML unescape error: {err}"))?;
                if in_total_tag && depth >= 2 {
                    total_text.push_str(&text);
                } else if in_page_tag && depth >= 2 {
                    page_text.push_str(&text);
                } else if in_target_tag && depth >= 2 {
                    target_text.push_str(&text);
                } else if in_item && active_field.is_some() && depth >= item_depth + 2 {
                    active_text.push_str(&text);
                }
            }
            Ok(Event::CData(e)) => {
                let text: &str = e.as_ref();
                if in_total_tag && depth >= 2 {
                    total_text.push_str(text);
                } else if in_page_tag && depth >= 2 {
                    page_text.push_str(text);
                } else if in_target_tag && depth >= 2 {
                    target_text.push_str(text);
                } else if in_item && active_field.is_some() && depth >= item_depth + 2 {
                    active_text.push_str(text);
                }
            }
            Ok(Event::End(e)) => {
                if depth == 0 {
                    return Err(anyhow!("unexpected closing tag in list XML"));
                }
                depth -= 1;
                let tag = e.name().as_ref().to_owned();
                if in_total_tag && depth == 1 {
                    let s = total_text.trim();
                    let n = s.parse::<usize>().map_err(|_| {
                        anyhow!(
                            "invalid non-numeric <{tag}> value in {} list XML: '{s}'",
                            spec.dir_name
                        )
                    })?;
                    if total_cnt.is_none() || tag == "totalCnt" {
                        total_cnt = Some(n);
                    }
                    in_total_tag = false;
                } else if in_page_tag && depth == 1 {
                    let s = page_text.trim();
                    if !s.is_empty() {
                        let pg = s.parse::<usize>().map_err(|_| {
                            anyhow!("invalid non-numeric <page> value in {} list XML: '{s}'", spec.dir_name)
                        })?;
                        page_no = Some(pg);
                    }
                    in_page_tag = false;
                } else if in_target_tag && depth == 1 {
                    let s = target_text.trim();
                    if !s.is_empty() {
                        target = Some(s.to_string());
                    }
                    in_target_tag = false;
                } else if in_item && depth == item_depth + 1 {
                    if let Some(f) = active_field.take() {
                        let v = active_text.trim().to_string();
                        if let Some(prev) = current_fields.get(f.as_str()) {
                            if prev != &v {
                                // 같은 필드가 다른 값(빈 태그 덮어쓰기 포함)으로 두 번 나오면 거부한다 (#767).
                                return Err(anyhow!(
                                    "conflicting duplicate <{f}> in an item of {} list XML: '{}' vs '{v}'",
                                    spec.dir_name,
                                    prev
                                ));
                            }
                        }
                        current_fields.insert(f, v);
                    }
                } else if in_item && depth == item_depth {
                    let (mut serial, body_id) =
                        compute_serial_and_body_id(&current_fields, spec.serial_spec);
                    if serial.is_empty() && spec.mode == crate::targets::TargetMode::ListOnly {
                        serial = sanitize_serial_part(&first_nonempty(&current_fields, spec.id_tags));
                    }
                    if serial.is_empty() {
                        // 일련번호가 빈 항목을 조용히 버리면 raw_total 에서도 빠져 대조를 통과한다 (#767).
                        return Err(anyhow!(
                            "{} list XML item without serial (tags: {:?})",
                            spec.dir_name,
                            current_fields.keys().collect::<Vec<_>>()
                        ));
                    }
                    if !is_safe_serial(&serial) {
                        return Err(anyhow!(
                            "unsafe serial '{serial}' in {} list XML",
                            spec.dir_name
                        ));
                    }
                    {
                        let raw_id = first_nonempty(&current_fields, spec.id_tags);
                        let law_id = if raw_id.is_empty() { serial.clone() } else { raw_id };
                        let name = first_nonempty(&current_fields, spec.name_tags);
                        let kind = first_nonempty(&current_fields, spec.kind_tags);
                        let eff = first_nonempty(&current_fields, spec.eff_tags);
                        let source = spec.source_tag.map(|st| {
                            current_fields
                                .get(st)
                                .map(|s| s.trim().to_string())
                                .unwrap_or_default()
                        });
                        let opt_field = |tag: Option<&str>| -> Option<String> {
                            tag.and_then(|t| current_fields.get(t))
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                        };
                        items.push(CatalogItem {
                            serial,
                            body_id,
                            law_id,
                            name,
                            kind,
                            eff,
                            source,
                            // 링크에 든 인증키가 catalog 에 그대로 남지 않게 저장 전에 가린다 (#767).
                            detail_link: opt_field(spec.detail_link_tag).map(|v| redact_oc(&v)),
                            org_name: opt_field(spec.org_name_tag),
                            org_code: opt_field(spec.org_code_tag),
                            evt_kind: opt_field(spec.evt_kind_tag),
                            evt_kind_code: opt_field(spec.evt_kind_code_tag),
                        });
                    }
                    in_item = false;
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(anyhow!("XML list parse error: {e}")),
            _ => {}
        }
        buf.clear();
    }

    if depth != 0 {
        return Err(anyhow!("unclosed XML tag in list XML"));
    }
    Ok(ListPage {
        total_cnt,
        page_no,
        target,
        root,
        items,
    })
}

/// Filters duplicate serials preserving first-seen order.
#[allow(dead_code)]
pub fn dedup_items(items: Vec<CatalogItem>) -> Vec<CatalogItem> {
    let mut seen = HashSet::with_capacity(items.len());
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        if seen.insert(it.serial.clone()) {
            out.push(it);
        }
    }
    out
}

/// Redacts the law.go.kr API key (OC) and URL userinfo from URLs or error strings so keys never
/// leak to logs (#767). Covers `OC=`, `OC%3D`, `"OC":"…"`, `OC: …`, `[OC=…]`, and newline-preceded
/// forms, all case-insensitively, plus `https://user:pass@host`.
fn split_encoded_delimiter_tail(val: &str) -> &str {
    let lower = val.to_ascii_lowercase();
    let mut cut: Option<usize> = None;
    for pat in ["%26", "%23", "%3b", "%22", "%27", "%5d", "%7d", "%3e", "\\u0026"] {
        if let Some(idx) = lower.find(pat) {
            cut = Some(cut.map_or(idx, |c| c.min(idx)));
        }
    }
    cut.map_or("", |idx| &val[idx..])
}

fn eq_ascii_ci(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

/// UTF-8 경로의 정규식과 같은 범위(쿼리 구분자 뒤 `oc` 키)만 바이트로 마스킹한다.
fn redact_list_xml_non_utf8(bytes: &[u8]) -> Vec<u8> {
    const DELIMS: &[u8] = b"&\"'<>#;,)]}>";
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        // 구분자: `?`·`&`·`&amp;`·인코딩 구분자(`%3f`·`%26` 등)
        let pre_len = if bytes[i] == b'?' || bytes[i] == b'&' {
            if eq_ascii_ci(&bytes[i..bytes.len().min(i + 5)], b"&amp;") {
                5
            } else {
                1
            }
        } else if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && matches!(bytes[i + 1], b'2' | b'3')
            && bytes[i + 2].is_ascii_hexdigit()
        {
            3
        } else {
            0
        };
        let key_at = i + pre_len;
        if pre_len > 0
            && key_at + 2 <= bytes.len()
            && eq_ascii_ci(&bytes[key_at..key_at + 2], b"oc")
        {
            // 구분자: 공백* (`=` | `%3d`) 공백*
            let mut j = key_at + 2;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let sep_len = if j < bytes.len() && bytes[j] == b'=' {
                1
            } else if j + 3 <= bytes.len() && eq_ascii_ci(&bytes[j..j + 3], b"%3d") {
                3
            } else {
                0
            };
            if sep_len > 0 {
                let mut val_at = j + sep_len;
                while val_at < bytes.len() && bytes[val_at].is_ascii_whitespace() {
                    val_at += 1;
                }
                let mut end = val_at;
                while end < bytes.len()
                    && !bytes[end].is_ascii_whitespace()
                    && !DELIMS.contains(&bytes[end])
                {
                    // 인코딩된 구분자(`%26` 등)부터는 값 뒤 파라미터로 남긴다.
                    if bytes[end] == b'%'
                        && end + 3 <= bytes.len()
                        && [b"26", b"23", b"3b", b"22", b"27", b"5d", b"7d", b"3e"]
                            .iter()
                            .any(|p| eq_ascii_ci(&bytes[end + 1..end + 3], p.as_slice()))
                    {
                        break;
                    }
                    end += 1;
                }
                if end > val_at {
                    out.extend_from_slice(&bytes[i..val_at]);
                    out.extend_from_slice(b"***");
                    i = end;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

/// 목록 XML 원본 바이트를 디스크에 저장하기 전에 URL 쿼리 안의 `OC` 인증키를 마스킹한다 (#767).
/// UTF-8 이 아닌 목록(EUC-KR 등)도 바이트 단위로 마스킹해, 인코딩이 다르다는 이유로
/// `OC=` 값이 원본 그대로 저장되지 않게 한다 (#814). 나머지 바이트는 건드리지 않는다.
pub fn redact_list_xml_bytes(bytes: &[u8]) -> Vec<u8> {
    let Ok(s) = std::str::from_utf8(bytes) else {
        return redact_list_xml_non_utf8(bytes);
    };
    static URL_OC_RX: OnceLock<Regex> = OnceLock::new();
    let rx = URL_OC_RX.get_or_init(|| {
        Regex::new(
            r#"(?i)(?P<pre>[?&]|&amp;|%[23][0-9a-f])(?P<key>oc)(?P<sep>\s*(?:=|%3d)\s*)(?P<val>[^&\s"'<>#;,)\]}>]+)"#,
        )
        .expect("valid URL OC redaction pattern")
    });
    rx.replace_all(s, |caps: &regex::Captures| {
        let tail = split_encoded_delimiter_tail(&caps["val"]);
        format!("{}{}{}***{tail}", &caps["pre"], &caps["key"], &caps["sep"])
    })
    .into_owned()
    .into_bytes()
}

pub fn redact_oc(s: &str) -> String {
    static OC_RX: OnceLock<Regex> = OnceLock::new();
    static USERINFO_RX: OnceLock<Regex> = OnceLock::new();
    let oc_rx = OC_RX.get_or_init(|| {
        Regex::new(
            r#"(?i)(?:(?P<esc>%[235][0-9a-f]|\\u00[235][0-9a-f])|\b)(?P<key>oc)(?P<sep>\s*(?:=|%3d|\\u003d)\s*|"\s*:\s*"|'\s*:\s*'|:\s*)(?P<val>[^&\s"'#;,)\]}>]+)"#,
        )
        .expect("valid OC redaction pattern")
    });
    let userinfo_rx = USERINFO_RX
        .get_or_init(|| Regex::new(r"(?i)(https?://)[^/\s@]+@").expect("valid userinfo pattern"));
    let once = oc_rx
        .replace_all(s, |caps: &regex::Captures| {
            let esc = caps.name("esc").map_or("", |m| m.as_str());
            let tail = split_encoded_delimiter_tail(&caps["val"]);
            format!("{esc}{}{}***{tail}", &caps["key"], &caps["sep"])
        })
        .into_owned();
    userinfo_rx.replace_all(&once, "$1***@").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::targets::find_target;

    #[test]
    fn validates_xml_verdicts() {
        let valid = br#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>1</totalCnt><law><id>1</id></law></LawSearch>"#;
        assert_eq!(validate_xml(valid), XmlVerdict::Valid);

        let short = b"<Law/>";
        assert!(matches!(validate_xml(short), XmlVerdict::Invalid(_)));

        let html = br#"<!DOCTYPE html PUBLIC "-//W3C//DTD XHTML 1.0"><html><body>Error</body></html>"#;
        assert!(matches!(validate_xml(html), XmlVerdict::HtmlError(_)));

        let unavail = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Law>일치하는 법령이 없습니다.</Law>".as_bytes();
        assert!(matches!(validate_xml(unavail), XmlVerdict::Unavailable(_)));

        let unclosed = br#"<?xml version="1.0"?><LawSearch><totalCnt>123456789012345678901234567890</totalCnt>"#;
        assert!(matches!(validate_xml(unclosed), XmlVerdict::Invalid(_)));

        let auth_err_with_children = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><Result>FAIL</Result><Msg>사용자 정보 검증에 실패하였습니다.</Msg></PrecService>".as_bytes();
        assert!(matches!(validate_xml(auth_err_with_children), XmlVerdict::ApiError(_)));
    }

    #[test]
    fn parses_standard_and_cdata_list_page() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<PrecSearch>
  <target>prec</target>
  <totalCnt>176472</totalCnt>
  <prec id="1">
    <판례일련번호>613735</판례일련번호>
    <사건명><![CDATA[증여와 의제배당]]></사건명>
    <사건번호>대법원-2025-두-34754</사건번호>
    <선고일자>2026.12.11</선고일자>
    <데이터출처명>국세법령정보시스템</데이터출처명>
  </prec>
</PrecSearch>"#;
        let spec = find_target("prec").unwrap();
        let (total, items) = parse_list_page(xml.as_bytes(), spec).unwrap();
        assert_eq!(total, Some(176472));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].serial, "613735");
        assert_eq!(items[0].name, "증여와 의제배당");
        assert_eq!(items[0].source.as_deref(), Some("국세법령정보시스템"));
    }

    #[test]
    fn parses_lstrm_ai_and_url_param_mst() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<lstrmAISearch>
  <target>lstrmAI</target>
  <검색결과개수>146378</검색결과개수>
  <법령용어 id="1">
    <법령용어명>양성훈련과정</법령용어명>
    <동음이의어존재여부>N</동음이의어존재여부>
    <용어간관계링크><![CDATA[/DRF/lawService.do?OC=secret&target=lstrmRlt&type=XML&MST=1418803]]></용어간관계링크>
  </법령용어>
</lstrmAISearch>"#;
        let spec = find_target("lstrmAI").unwrap();
        let (total, items) = parse_list_page(xml.as_bytes(), spec).unwrap();
        assert_eq!(total, Some(146378));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].serial, "1418803");
        assert_eq!(items[0].law_id, "1418803");
        assert_eq!(items[0].name, "양성훈련과정");
    }

    #[test]
    fn parses_composite_serials() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<LawSearch>
  <totalCnt>984</totalCnt>
  <law>
    <법령일련번호>100</법령일련번호>
    <조문일련번호>200</조문일련번호>
    <법령ID>001234</법령ID>
    <법령명한글>테스트법</법령명한글>
    <조문제목>목적</조문제목>
    <법령시행일자>20260101</법령시행일자>
  </law>
</LawSearch>"#;
        let spec = find_target("drlaw").unwrap();
        let (total, items) = parse_list_page(xml.as_bytes(), spec).unwrap();
        assert_eq!(total, Some(984));
        assert_eq!(items[0].serial, "100_200");
        assert_eq!(items[0].law_id, "001234");

        // 보조 태그(조문일련번호)가 비어 있어도 주 태그(법령일련번호)만으로 드롭되지 않아야 함 (#538)
        let partial_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<LawSearch>
  <totalCnt>1</totalCnt>
  <law>
    <법령일련번호>100</법령일련번호>
    <조문일련번호></조문일련번호>
    <법령ID>001234</법령ID>
    <법령명한글>테스트법</법령명한글>
  </law>
</LawSearch>"#;
        let (_, partial_items) = parse_list_page(partial_xml.as_bytes(), spec).unwrap();
        assert_eq!(partial_items.len(), 1);
        assert_eq!(partial_items[0].serial, "100");

        // ListOnly 타깃(lsAbrv)은 법령일련번호가 비어도 법령ID 폴백으로 수집되어야 함 (#538)
        let abrv_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<LawSearch>
  <totalCnt>1</totalCnt>
  <law>
    <법령일련번호></법령일련번호>
    <법령ID>009999</법령ID>
    <법령명한글>민법</법령명한글>
    <법령약칭명>민법</법령약칭명>
  </law>
</LawSearch>"#;
        let abrv_spec = find_target("lsAbrv").unwrap();
        let (_, abrv_items) = parse_list_page(abrv_xml.as_bytes(), abrv_spec).unwrap();
        assert_eq!(abrv_items.len(), 1);
        assert_eq!(abrv_items[0].serial, "009999");
        assert_eq!(abrv_items[0].law_id, "009999");
    }

    #[test]
    fn redacts_oc_in_strings() {
        let raw = "https://www.law.go.kr/DRF/lawService.do?OC=my_secret_key&target=law&MST=1";
        let red = redact_oc(raw);
        assert!(!red.contains("my_secret_key"));
        assert!(red.contains("OC=***&target=law"));

        let lower = "https://www.law.go.kr/DRF/lawService.do?oc=another_secret&target=law";
        let red_lower = redact_oc(lower);
        assert!(!red_lower.contains("another_secret"));
        assert!(red_lower.contains("oc=***&target=law"));

        let escaped = "https://www.law.go.kr/DRF/lawService.do?target=law&amp;OC=xml_secret&amp;type=XML";
        let red_escaped = redact_oc(escaped);
        assert!(!red_escaped.contains("xml_secret"));
        assert!(red_escaped.contains("&amp;OC=***&amp;type=XML"));

        let frag = "https://www.law.go.kr/DRF/lawService.do?OC=frag_secret#section";
        let red_frag = redact_oc(frag);
        assert!(!red_frag.contains("frag_secret"));
        assert!(red_frag.ends_with("OC=***#section"));
    }

    #[test]
    fn extract_url_param_handles_relative_path_without_leading_slash() {
        assert_eq!(
            extract_url_param("DRF/lawService.do?MST=12345&target=law", "MST").as_deref(),
            Some("12345")
        );
        assert_eq!(
            extract_url_param("MST=98765&target=law", "MST").as_deref(),
            Some("98765")
        );
    }

    #[test]
    fn parses_eflaw_multiple_efyd_editions_for_same_mst() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<LawSearch>
  <totalCnt>3</totalCnt>
  <law>
    <법령일련번호>555</법령일련번호>
    <법령ID>001234</법령ID>
    <법령명한글>단계시행법</법령명한글>
    <법령구분명>법률</법령구분명>
    <시행일자>20260701</시행일자>
  </law>
  <law>
    <법령일련번호>555</법령일련번호>
    <법령ID>001234</법령ID>
    <법령명한글>단계시행법</법령명한글>
    <법령구분명>법률</법령구분명>
    <시행일자>20270101</시행일자>
  </law>
  <law>
    <법령일련번호>556</법령일련번호>
    <법령ID>001235</법령ID>
    <법령명한글>시행일미상법</법령명한글>
    <법령구분명>법률</법령구분명>
    <시행일자></시행일자>
  </law>
</LawSearch>"#;
        for target in ["eflaw_current", "eflaw_upcoming", "eflaw_history"] {
            let spec = find_target(target).unwrap();
            let (total, items) = parse_list_page(xml.as_bytes(), spec).unwrap();
            assert_eq!(total, Some(3));
            let deduped = dedup_items(items);
            assert_eq!(deduped.len(), 3, "{target} must keep both efYd editions");
            assert_eq!(deduped[0].serial, "555_20260701");
            assert_eq!(deduped[0].body_id.as_deref(), Some("555"));
            assert_eq!(deduped[0].eff, "20260701");
            assert_eq!(deduped[1].serial, "555_20270101");
            assert_eq!(deduped[1].body_id.as_deref(), Some("555"));
            assert_eq!(deduped[1].eff, "20270101");
            assert_eq!(deduped[2].serial, "556");
            assert_eq!(deduped[2].body_id, None);
        }
    }

    #[test]
    fn validate_body_xml_requires_identity_rejects_empty_domain_and_handles_nested_tags_elaw_and_derived() {
        let make_item = |serial: &str, law_id: &str| CatalogItem {
            serial: serial.to_string(),
            body_id: None,
            law_id: law_id.to_string(),
            name: String::new(),
            kind: String::new(),
            eff: String::new(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };

        let prec_spec = find_target("prec").unwrap();
        let prec_item = make_item("7001", "7001");
        // 1) 빈 도메인 태그(<판례내용/>) 및 신원 태그 누락 응답은 거부되어야 함 (#588)
        let empty_domain = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례내용/></PrecService>"#;
        assert!(
            !matches!(validate_body_xml(empty_domain.as_bytes(), prec_spec, &prec_item, "7001", false), XmlVerdict::Valid),
            "빈 도메인 태그 본문은 거부되어야 함"
        );
        let no_identity = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례내용>판례 본문 텍스트가 충분히 존재합니다.</판례내용></PrecService>"#;
        assert!(
            !matches!(validate_body_xml(no_identity.as_bytes(), prec_spec, &prec_item, "7001", false), XmlVerdict::Valid),
            "일련번호/ID 가 전혀 없는 본문은 거부되어야 함"
        );

        // 2) 중첩 자식 태그(<span>)가 들어간 인증 오류 메시지도 텍스트 유실 없이 ApiError 로 포착되어야 함
        let nested_err = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><Result>OK</Result><Msg><span>사용자 정보 검증에 실패하였습니다.</span></Msg><판례정보일련번호>7001</판례정보일련번호><판례내용>본문</판례내용></PrecService>"#;
        assert!(
            matches!(validate_xml(nested_err.as_bytes()), XmlVerdict::ApiError(_)),
            "중첩 자식 태그 내부의 인증 실패 메시지도 탐지되어야 함"
        );

        // 3) 영문법령(elaw) <Law><InfSection> 루트 및 파생 관계(lsRlt) <lsRltSearch>/<검색결과개수> 정상 허용
        let elaw_spec = find_target("elaw").unwrap();
        let elaw_item = make_item("102331", "003112");
        let elaw_xml = r#"<?xml version="1.0" encoding="utf-8"?><Law><InfSection><lsId>003112</lsId><lsNmEng>TEST ACT</lsNmEng></InfSection><JoSection><Jo No="1"><joCts>Article 1</joCts></Jo></JoSection></Law>"#;
        assert_eq!(
            validate_body_xml(elaw_xml.as_bytes(), elaw_spec, &elaw_item, "102331", false),
            XmlVerdict::Valid
        );

        let lsrlt_spec = find_target("lsRlt").unwrap();
        let lsrlt_item = make_item("000001", "000001");
        let lsrlt_xml = r#"<?xml version="1.0" encoding="UTF-8"?><lsRltSearch><target>lsRlt</target><검색결과개수>1</검색결과개수><법령 id="1"><기준법령ID>000001</기준법령ID><기준법령명>시험법</기준법령명></법령></lsRltSearch>"#;
        assert_eq!(
            validate_body_xml(lsrlt_xml.as_bytes(), lsrlt_spec, &lsrlt_item, "000001", false),
            XmlVerdict::Valid
        );

        // 4) 목록 XML 비숫자 totalCnt, 누락 totalCnt, <page> 불일치 거부 (#588)
        let law_spec = find_target("law").unwrap();
        let nan_total = r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>NaN</totalCnt></LawSearch>"#;
        assert!(parse_list_page(nan_total.as_bytes(), law_spec).is_err());
        let missing_total = r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><law><법령일련번호>1</법령일련번호></law></LawSearch>"#;
        assert!(parse_list_page_checked(missing_total.as_bytes(), law_spec, 1).is_err());
        let wrong_page = r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>200</totalCnt><page>1</page><law><법령일련번호>1</법령일련번호></law></LawSearch>"#;
        assert!(parse_list_page_checked(wrong_page.as_bytes(), law_spec, 2).is_err());
    }

    #[test]
    fn domain_tags_accept_nine_reason_and_verdict_sections_with_inv10_controls() {
        let prec_spec = find_target("prec").unwrap();
        let item = CatalogItem {
            serial: "7001".to_string(),
            body_id: None,
            law_id: "7001".to_string(),
            name: String::new(),
            kind: String::new(),
            eff: String::new(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };

        // INV-10 양성: DOMAIN_TAGS 밖 신원 대체 태그(<판례일련번호>)는 그 자체로 도메인 본문이
        // 아니므로, 추가한 9개 태그 각각의 단독 비공백 내용이 Valid 를 만들어야 한다.
        // (<판례정보일련번호>는 이미 DOMAIN_TAGS 안이므로 대체 신원으로 쓰지 않는다.)
        for tag in [
            "이유",
            "요지",
            "개요",
            "시정권고사항",
            "쟁점",
            "판단요지",
            "주문요지",
            "판정사항",
            "내용",
        ] {
            let body = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례일련번호>7001</판례일련번호><{tag}>본문 텍스트가 충분히 존재하는 도메인 섹션입니다.</{tag}></PrecService>"#
            );
            assert_eq!(
                validate_body_xml(body.as_bytes(), prec_spec, &item, "7001", false),
                XmlVerdict::Valid,
                "<{tag}> 단독 본문은 Valid 여야 함"
            );
        }

        // INV-10 음성 대조: DOMAIN_TAGS 밖 skip 전용 태그 단독은 대체 신원 태그가 있어도
        // 도메인 내용으로 인정하지 않고 ApiError 로 거부한다.
        let outside = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례일련번호>7001</판례일련번호><대체태그>본문 텍스트가 충분히 존재하는 섹션입니다.</대체태그></PrecService>"#;
        for tag in ["별지", "심판대상조문", "청구취지", "처분요지", "소청이유", "배경"] {
            let body = outside.replace("대체태그", tag);
            let verdict = validate_body_xml(body.as_bytes(), prec_spec, &item, "7001", false);
            assert!(
                matches!(verdict, XmlVerdict::ApiError(_)),
                "<{tag}> 단독 본문은 ApiError 여야 함: {verdict:?}"
            );
        }

        // 대체 신원 태그만 있고 도메인 내용 태그가 없으면 여전히 거부한다.
        let identity_only = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례일련번호>7001</판례일련번호></PrecService>"#;
        assert!(matches!(
            validate_body_xml(identity_only.as_bytes(), prec_spec, &item, "7001", false),
            XmlVerdict::ApiError(_)
        ));

        // INV-10 공백 전용 음성 대조 (validNB-1): 추가된 9개 DOMAIN_TAGS 가 공백만(ASCII/유니코드 공백
        // Text, CData, GeneralRef 문자 참조, 빈 태그, 자가 종료, 중첩 공백 자식) 담은 경우 비공백 도메인
        // 본문으로 오인하지 않고 ApiError 로 거부해야 하며, 비공백 CData/GeneralRef/중첩 본문은 수용해야 한다.
        for tag in [
            "이유",
            "요지",
            "개요",
            "시정권고사항",
            "쟁점",
            "판단요지",
            "주문요지",
            "판정사항",
            "내용",
        ] {
            for (case_label, fragment) in [
                ("ascii_ws_text", format!("<{tag}> \n\t\r </{tag}>")),
                (
                    "unicode_ws_text",
                    format!("<{tag}>\u{3000}\u{00A0} </{tag}>"),
                ),
                (
                    "ws_cdata",
                    format!("<{tag}><![CDATA[  \n\t\r\u{3000} ]]></{tag}>"),
                ),
                (
                    "ws_general_ref",
                    format!("<{tag}>&#32;&#10;&#9;&#x0D;&#x3000;</{tag}>"),
                ),
                ("empty_pair", format!("<{tag}></{tag}>")),
                ("self_closing", format!("<{tag}/>")),
                (
                    "nested_ws_children",
                    format!(
                        "<{tag}><p> \n\t </p><p><![CDATA[  \t ]]></p><p>&#32;&#x09;</p></{tag}>"
                    ),
                ),
            ] {
                let body = format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례일련번호>7001</판례일련번호>{fragment}</PrecService>"#
                );
                let verdict = validate_body_xml(body.as_bytes(), prec_spec, &item, "7001", false);
                match &verdict {
                    XmlVerdict::ApiError(msg) => assert!(
                        msg.contains("without non-empty domain content elements"),
                        "<{tag}> ({case_label}) 예상 외 ApiError 메시지: {msg}"
                    ),
                    other => panic!(
                        "<{tag}> ({case_label}) 공백 전용 섹션은 ApiError 여야 함: {other:?}"
                    ),
                }
            }

            for (pos_label, pos_fragment) in [
                (
                    "non_ws_cdata",
                    format!("<{tag}><![CDATA[ 비공백 CDATA 도메인 본문 ]]></{tag}>"),
                ),
                ("non_ws_general_ref", format!("<{tag}>&#xAC00;</{tag}>")),
                (
                    "non_ws_nested",
                    format!("<{tag}><p> 비공백 중첩 본문 </p></{tag}>"),
                ),
            ] {
                let body = format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례일련번호>7001</판례일련번호>{pos_fragment}</PrecService>"#
                );
                assert_eq!(
                    validate_body_xml(body.as_bytes(), prec_spec, &item, "7001", false),
                    XmlVerdict::Valid,
                    "<{tag}> ({pos_label}) 비공백 본문은 Valid 여야 함"
                );
            }
        }
    }

    #[test]
    fn list_pages_are_checked_for_target_root_duplicates_and_empty_serials() {
        let law_spec = find_target("law").unwrap();

        // 1) 다른 타깃의 목록 페이지(<target>prec</target>)를 복사해 넣으면 거부 (#767)
        let other_target = r#"<?xml version="1.0" encoding="UTF-8"?><PrecSearch><target>prec</target><totalCnt>1</totalCnt><law><법령일련번호>1</법령일련번호><법령ID>000001</법령ID><법령명한글>가법</법령명한글></law></PrecSearch>"#;
        let err = parse_list_page_checked(other_target.as_bytes(), law_spec, 1).unwrap_err();
        assert!(err.to_string().contains("target mismatch"), "{err}");

        // 2) 본문 XML 을 목록 페이지 자리에 놓으면 거부 (#767)
        let body_as_list = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>7001</판례정보일련번호><판례내용>본문</판례내용></PrecService>"#;
        let err = parse_list_page_checked(body_as_list.as_bytes(), law_spec, 1).unwrap_err();
        assert!(err.to_string().contains("looks like body XML"), "{err}");

        // 3) <totalCnt> 가 두 번 나오면 어느 값이 참인지 알 수 없으므로 거부 (#767)
        let dup_total = r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>1</totalCnt><totalCnt>2</totalCnt><law><법령일련번호>1</법령일련번호><법령ID>000001</법령ID></law></LawSearch>"#;
        assert!(parse_list_page(dup_total.as_bytes(), law_spec).is_err());

        // 4) 한 항목 안에서 같은 필드가 다른 값(빈 태그 덮어쓰기 포함)으로 두 번 나오면 거부 (#767)
        let dup_field = r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>1</totalCnt><law><법령일련번호>1</법령일련번호><법령일련번호>2</법령일련번호><법령ID>000001</법령ID></law></LawSearch>"#;
        let err = parse_list_page(dup_field.as_bytes(), law_spec).unwrap_err();
        assert!(err.to_string().contains("duplicate"), "{err}");

        let dup_empty_wipe = r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>1</totalCnt><law><법령일련번호>1</법령일련번호><법령ID>000001</법령ID><시행일자>20260101</시행일자><시행일자></시행일자></law></LawSearch>"#;
        let err = parse_list_page(dup_empty_wipe.as_bytes(), law_spec).unwrap_err();
        assert!(err.to_string().contains("duplicate"), "{err}");

        let dup_target = r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><target>prec</target><target>law</target><totalCnt>1</totalCnt><law><법령일련번호>1</법령일련번호><법령ID>000001</법령ID></law></LawSearch>"#;
        let err = parse_list_page_checked(dup_target.as_bytes(), law_spec, 1).unwrap_err();
        assert!(err.to_string().contains("duplicate <target>"), "{err}");

        // 5) 일련번호가 빈 항목을 조용히 버리지 않는다 (#767)
        let empty_serial = r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>1</totalCnt><law><법령ID>000001</법령ID><법령명한글>가법</법령명한글></law></LawSearch>"#;
        let err = parse_list_page(empty_serial.as_bytes(), law_spec).unwrap_err();
        assert!(err.to_string().contains("without serial"), "{err}");
    }

    #[test]
    fn body_identity_uses_primary_value_only() {
        let law_spec = find_target("law").unwrap();
        let item = |serial: &str, kind: &str, eff: &str| CatalogItem {
            serial: serial.to_string(),
            body_id: None,
            law_id: "001234".to_string(),
            name: "시험법".to_string(),
            kind: kind.to_string(),
            eff: eff.to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };

        // 주 일련번호가 틀려도 뒤에 맞는 값이 섞이면 통과하던 경계 (#767)
        let mixed_serial = r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보><법령일련번호>999999</법령일련번호><법령일련번호>253527</법령일련번호><법령ID>001234</법령ID><법종구분>법률</법종구분><시행일자>20260101</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조 목적</조문내용></조문단위></조문></법령>"#;
        assert!(
            !matches!(
                validate_body_xml(mixed_serial.as_bytes(), law_spec, &item("253527", "법률", "20260101"), "253527", true),
                XmlVerdict::Valid
            ),
            "주 일련번호가 다르면 뒤에 맞는 값이 있어도 거부해야 함"
        );

        // 종류가 틀려도 다른 종류 값이 섞이면 통과하던 경계 (#767)
        let mixed_kind = r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보><법령일련번호>253527</법령일련번호><법령ID>001234</법령ID><법종구분>대통령령</법종구분><법종구분>법률</법종구분><시행일자>20260101</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조 목적</조문내용></조문단위></조문></법령>"#;
        assert!(
            !matches!(
                validate_body_xml(mixed_kind.as_bytes(), law_spec, &item("253527", "법률", "20260101"), "253527", true),
                XmlVerdict::Valid
            ),
            "주 종류 값이 다르면 뒤에 맞는 값이 있어도 거부해야 함"
        );

        // 날짜도 첫 값만 대조한다 (#767)
        let mixed_date = r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보><법령일련번호>253527</법령일련번호><법령ID>001234</법령ID><법종구분>법률</법종구분><시행일자>20250101</시행일자><시행일자>20260101</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조 목적</조문내용></조문단위></조문></법령>"#;
        assert!(
            !matches!(
                validate_body_xml(mixed_date.as_bytes(), law_spec, &item("253527", "법률", "20260101"), "253527", true),
                XmlVerdict::Valid
            ),
            "첫 시행일자가 다르면 거부해야 함"
        );

        // 주 일련번호가 틀린데 우연히 law_id("001234")와 같아도 거부해야 한다 (#767)
        let serial_equals_law_id = r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보><법령일련번호>001234</법령일련번호><법령ID>001234</법령ID><법종구분>법률</법종구분><시행일자>20260101</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조 목적</조문내용></조문단위></조문></법령>"#;
        assert!(
            !matches!(
                validate_body_xml(serial_equals_law_id.as_bytes(), law_spec, &item("253527", "법률", "20260101"), "253527", true),
                XmlVerdict::Valid
            ),
            "법령일련번호 자리에 law_id 가 들어온 응답은 거부해야 함"
        );
    }

    #[test]
    fn law_body_date_differs_from_catalog_eff_allowed_only_in_narrow_case() {
        // #14: law 카탈로그 eff 는 시행예정 포함 최신 시행일자이고 본문 기본 응답은
        // 현행 단계라 본문 시행일자가 과거일 수 있다. serial(MST)/law_id/종류가
        // 명시 일치하는 law 본문만 허용하고, 나머지는 정확 일치를 유지한다 (INV-10).
        let law_spec = find_target("law").unwrap();
        let item = |eff: &str| CatalogItem {
            serial: "253527".to_string(),
            body_id: None,
            law_id: "001234".to_string(),
            name: "시험법".to_string(),
            kind: "법률".to_string(),
            eff: eff.to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };
        let law_body = |meta: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보>{meta}</기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조 목적</조문내용></조문단위></조문></법령>"#
            )
        };
        let full_meta = |date: &str| {
            format!(
                "<법령일련번호>253527</법령일련번호><법령ID>001234</법령ID><법종구분>법률</법종구분><공포일자>20251231</공포일자><시행일자>{date}</시행일자>"
            )
        };

        // 양성: 본문 시행일자(20260101) < 카탈로그 eff(20260701), 신원 전부 일치.
        let upcoming = law_body(&full_meta("20260101"));
        assert_eq!(
            validate_body_xml(upcoming.as_bytes(), law_spec, &item("20260701"), "253527", true),
            XmlVerdict::Valid
        );
        // 양성 대조: 정확 일치와 같은 날짜 중복은 기존대로 통과한다.
        assert_eq!(
            validate_body_xml(
                law_body(&full_meta("20260701")).as_bytes(),
                law_spec,
                &item("20260701"),
                "253527",
                true
            ),
            XmlVerdict::Valid
        );
        let dup_same_date = law_body(
            "<법령일련번호>253527</법령일련번호><법령ID>001234</법령ID><법종구분>법률</법종구분><시행일자>20260101</시행일자><시행일자>20260101</시행일자>",
        );
        assert_eq!(
            validate_body_xml(dup_same_date.as_bytes(), law_spec, &item("20260701"), "253527", true),
            XmlVerdict::Valid
        );

        // 음성: 출처 미확인 캐시(require_xml_date)에는 허용하지 않는다(과소무효화 방지).
        let verdict = validate_body_xml_with_date_policy(
            upcoming.as_bytes(),
            law_spec,
            &item("20260701"),
            "253527",
            true,
            true,
        );
        assert!(
            matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body date mismatch")),
            "미확인 캐시는 정확 일치를 요구해야 함: {verdict:?}"
        );

        // 양성: 반대 단계 조합(본문 시행일자가 카탈로그 eff 보다 미래)도 같은 근거로 허용한다.
        assert_eq!(
            validate_body_xml(
                law_body(&full_meta("20270101")).as_bytes(),
                law_spec,
                &item("20260701"),
                "253527",
                true
            ),
            XmlVerdict::Valid
        );
        // 양성: 날짜 격차에는 상한이 없다(의도). 과거·미래 어느 방향이든 격차 크기와
        // 무관하게 같은 근거(serial(MST)·법령ID·종류 일치)로 허용한다.
        for date in ["19900101", "20991231"] {
            assert_eq!(
                validate_body_xml(
                    law_body(&full_meta(date)).as_bytes(),
                    law_spec,
                    &item("20260701"),
                    "253527",
                    true
                ),
                XmlVerdict::Valid,
                "law 시행일자 격차 상한 없음(의도): {date}"
            );
        }
        // 양성: 실제 law 본문처럼 법령일련번호 태그가 없어도 law_id/종류 일치면 허용한다.
        let no_serial = law_body(
            "<법령ID>001234</법령ID><법종구분>법률</법종구분><공포일자>20251231</공포일자><시행일자>20260101</시행일자>",
        );
        assert_eq!(
            validate_body_xml(no_serial.as_bytes(), law_spec, &item("20260701"), "253527", true),
            XmlVerdict::Valid
        );

        // 음성: 달력 날짜가 아니면 허용하지 않는다.
        for (label, eff, date) in [
            ("invalid_body_day", "20260701", "20260230"),
            ("invalid_body_month", "20260701", "20261301"),
            ("invalid_catalog_eff", "20261301", "20260101"),
            ("zero_body_date", "20260701", "00000000"),
        ] {
            let verdict = validate_body_xml(
                law_body(&full_meta(date)).as_bytes(),
                law_spec,
                &item(eff),
                "253527",
                true,
            );
            assert!(
                matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body date mismatch")),
                "{label} 은 거부해야 함: {verdict:?}"
            );
        }

        // 음성: 신원 태그가 없거나 다른 값이 섞이면 허용하지 않는다.
        for (label, meta) in [
            (
                "missing_law_id",
                "<법령일련번호>253527</법령일련번호><법종구분>법률</법종구분><시행일자>20260101</시행일자>",
            ),
            (
                "missing_kind",
                "<법령일련번호>253527</법령일련번호><법령ID>001234</법령ID><시행일자>20260101</시행일자>",
            ),
            (
                "mixed_serial",
                "<법령일련번호>253527</법령일련번호><법령일련번호>999999</법령일련번호><법령ID>001234</법령ID><법종구분>법률</법종구분><시행일자>20260101</시행일자>",
            ),
            (
                "mixed_law_id",
                "<법령일련번호>253527</법령일련번호><법령ID>001234</법령ID><법령ID>009999</법령ID><법종구분>법률</법종구분><시행일자>20260101</시행일자>",
            ),
            (
                "mixed_kind_tag",
                "<법령일련번호>253527</법령일련번호><법령ID>001234</법령ID><법종구분>법률</법종구분><법령구분명>대통령령</법령구분명><시행일자>20260101</시행일자>",
            ),
            (
                "mixed_kind_same_tag",
                "<법령일련번호>253527</법령일련번호><법령ID>001234</법령ID><법종구분>법률</법종구분><법종구분>대통령령</법종구분><시행일자>20260101</시행일자>",
            ),
            (
                "mixed_date",
                "<법령일련번호>253527</법령일련번호><법령ID>001234</법령ID><법종구분>법률</법종구분><시행일자>20260101</시행일자><시행일자>20250101</시행일자>",
            ),
            (
                "unparseable_date_mixed",
                "<법령일련번호>253527</법령일련번호><법령ID>001234</법령ID><법종구분>법률</법종구분><시행일자>20260101</시행일자><시행일자>미정</시행일자>",
            ),
            (
                "serial_mismatch",
                "<법령일련번호>999999</법령일련번호><법령ID>001234</법령ID><법종구분>법률</법종구분><시행일자>20260101</시행일자>",
            ),
            (
                "law_id_mismatch",
                "<법령일련번호>253527</법령일련번호><법령ID>009999</법령ID><법종구분>법률</법종구분><시행일자>20260101</시행일자>",
            ),
            (
                "kind_mismatch",
                "<법령일련번호>253527</법령일련번호><법령ID>001234</법령ID><법종구분>대통령령</법종구분><시행일자>20260101</시행일자>",
            ),
        ] {
            let verdict =
                validate_body_xml(law_body(meta).as_bytes(), law_spec, &item("20260701"), "253527", true);
            assert!(
                matches!(verdict, XmlVerdict::ApiError(_)),
                "{label} 은 거부해야 함: {verdict:?}"
            );
        }

        // 음성: 카탈로그 kind/law_id 가 비어 있으면 신원 확정 근거가 없어 허용하지 않는다.
        let mut no_kind = item("20260701");
        no_kind.kind = String::new();
        assert!(matches!(
            validate_body_xml(upcoming.as_bytes(), law_spec, &no_kind, "253527", true),
            XmlVerdict::ApiError(_)
        ));
        let mut no_law_id = item("20260701");
        no_law_id.law_id = String::new();
        assert!(matches!(
            validate_body_xml(upcoming.as_bytes(), law_spec, &no_law_id, "253527", true),
            XmlVerdict::ApiError(_)
        ));

        // 음성: eflaw_upcoming 은 efYd=eff 로 단계 본문을 직접 받으므로 정확 일치 유지.
        let eflaw_spec = find_target("eflaw_upcoming").unwrap();
        let mut eflaw_item = item("20260701");
        eflaw_item.serial = "253527_20260701".to_string();
        eflaw_item.body_id = Some("253527".to_string());
        let verdict = validate_body_xml(
            upcoming.as_bytes(),
            eflaw_spec,
            &eflaw_item,
            "253527",
            true,
        );
        assert!(
            matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body date mismatch")),
            "eflaw_upcoming 은 정확 일치를 유지해야 함: {verdict:?}"
        );

        // 음성: admrul 등 다른 시행일자 타깃은 실측 전까지 정확 일치 유지.
        let admrul_spec = find_target("admrul").unwrap();
        let admrul_item = CatalogItem {
            serial: "7001".to_string(),
            body_id: None,
            law_id: "7001".to_string(),
            name: "시험규칙".to_string(),
            kind: "고시".to_string(),
            eff: "20260701".to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };
        let admrul_body = r#"<?xml version="1.0" encoding="UTF-8"?><행정규칙><행정규칙기본정보><행정규칙일련번호>7001</행정규칙일련번호><행정규칙ID>7001</행정규칙ID><행정규칙종류>고시</행정규칙종류><시행일자>20260101</시행일자></행정규칙기본정보><조문><조문내용>제1조 목적</조문내용></조문></행정규칙>"#;
        let verdict = validate_body_xml(admrul_body.as_bytes(), admrul_spec, &admrul_item, "7001", true);
        assert!(
            matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body date mismatch")),
            "admrul 은 정확 일치를 유지해야 함: {verdict:?}"
        );

        // 음성: prec 선고일자·detc 종국일자는 과거여도 정확 일치 유지.
        for (target, body, serial, kind) in [
            (
                "prec",
                r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>7001</판례정보일련번호><사건번호>2026도1</사건번호><선고일자>20260101</선고일자><판례내용>판례 본문 텍스트가 충분히 존재합니다.</판례내용></PrecService>"#,
                "7001",
                "2026도1",
            ),
            (
                "detc",
                r#"<?xml version="1.0" encoding="UTF-8"?><DetcService><헌재결정례일련번호>7002</헌재결정례일련번호><사건번호>2026헌마1</사건번호><종국일자>20260101</종국일자><전문>결정 전문 텍스트가 충분히 존재합니다.</전문></DetcService>"#,
                "7002",
                "2026헌마1",
            ),
        ] {
            let spec = find_target(target).unwrap();
            let mut it = item("20260701");
            it.serial = serial.to_string();
            it.law_id = serial.to_string();
            it.kind = kind.to_string();
            let verdict = validate_body_xml(body.as_bytes(), spec, &it, serial, true);
            assert!(
                matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body date mismatch")),
                "{target} 은 정확 일치를 유지해야 함: {verdict:?}"
            );
        }
    }

    #[test]
    fn admrul_kind_org_prefix_allowed_only_with_identity_match() {
        // #14: admrul 카탈로그 종류는 기관명+종류, 본문 종류는 종류만이라 정확
        // 일치가 성립하지 않는다. serial/law_id 명시 일치를 전제로 접두사만
        // 정규화하고, 다른 종류·다른 기관 본문은 거부한다 (INV-10).
        let spec = find_target("admrul").unwrap();
        let item = |kind: &str| CatalogItem {
            serial: "7001".to_string(),
            body_id: None,
            law_id: "7001".to_string(),
            name: "시험훈령".to_string(),
            kind: kind.to_string(),
            eff: "20260101".to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };
        let body = |meta: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><행정규칙><행정규칙기본정보>{meta}</행정규칙기본정보><조문><조문내용>제1조 목적</조문내용></조문></행정규칙>"#
            )
        };
        let full = |kind: &str| {
            format!(
                "<행정규칙일련번호>7001</행정규칙일련번호><행정규칙ID>7001</행정규칙ID><행정규칙종류>{kind}</행정규칙종류><시행일자>20260101</시행일자>"
            )
        };

        // 양성: 기관 접두사 + 본문 종류, 신원 일치.
        assert_eq!(
            validate_body_xml(body(&full("훈령")).as_bytes(), spec, &item("고용노동부훈령"), "7001", true),
            XmlVerdict::Valid
        );
        assert_eq!(
            validate_body_xml(
                body(&full("고시")).as_bytes(),
                spec,
                &item("10.29이태원참사 진상규명과 재발방지를 위한 특별조사위원회고시"),
                "7001",
                true
            ),
            XmlVerdict::Valid
        );
        // 양성 대조: 정확 일치와 공백 차이만 있는 경우는 기존대로 통과한다.
        assert_eq!(
            validate_body_xml(body(&full("훈령")).as_bytes(), spec, &item("훈령"), "7001", true),
            XmlVerdict::Valid
        );
        assert_eq!(
            validate_body_xml(
                body(&full("훈령")).as_bytes(),
                spec,
                &item("고용노동부 훈령"),
                "7001",
                true
            ),
            XmlVerdict::Valid
        );

        // 음성: 다른 종류 본문은 접미사가 아니므로 거부한다.
        for (label, catalog_kind, body_kind) in [
            ("other_kind", "고용노동부훈령", "고시"),
            ("kind_superstring", "훈령", "고용노동부훈령"),
            ("partial_suffix", "고용노동부훈령", "령"),
            ("unrelated", "고용노동부훈령", "예규"),
        ] {
            let verdict = validate_body_xml(
                body(&full(body_kind)).as_bytes(),
                spec,
                &item(catalog_kind),
                "7001",
                true,
            );
            assert!(
                matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body kind mismatch")),
                "{label} 은 거부해야 함: {verdict:?}"
            );
        }

        // 음성: 다른 기관 본문(serial/law_id 불일치)은 종류가 접미사여도 거부한다.
        for (label, meta) in [
            (
                "other_org_serial",
                "<행정규칙일련번호>9999</행정규칙일련번호><행정규칙ID>7001</행정규칙ID><행정규칙종류>훈령</행정규칙종류><시행일자>20260101</시행일자>",
            ),
            (
                "other_org_id",
                "<행정규칙일련번호>7001</행정규칙일련번호><행정규칙ID>9999</행정규칙ID><행정규칙종류>훈령</행정규칙종류><시행일자>20260101</시행일자>",
            ),
            (
                "missing_serial",
                "<행정규칙ID>7001</행정규칙ID><행정규칙종류>훈령</행정규칙종류><시행일자>20260101</시행일자>",
            ),
            (
                "missing_id",
                "<행정규칙일련번호>7001</행정규칙일련번호><행정규칙종류>훈령</행정규칙종류><시행일자>20260101</시행일자>",
            ),
            (
                "mixed_serial",
                "<행정규칙일련번호>7001</행정규칙일련번호><행정규칙일련번호>9999</행정규칙일련번호><행정규칙ID>7001</행정규칙ID><행정규칙종류>훈령</행정규칙종류><시행일자>20260101</시행일자>",
            ),
            (
                "mixed_kind",
                "<행정규칙일련번호>7001</행정규칙일련번호><행정규칙ID>7001</행정규칙ID><행정규칙종류>훈령</행정규칙종류><행정규칙종류>고시</행정규칙종류><시행일자>20260101</시행일자>",
            ),
        ] {
            let verdict =
                validate_body_xml(body(meta).as_bytes(), spec, &item("고용노동부훈령"), "7001", true);
            assert!(
                matches!(verdict, XmlVerdict::ApiError(_)),
                "{label} 은 거부해야 함: {verdict:?}"
            );
        }

        // 음성: 카탈로그 law_id 가 비어 있으면 신원 확정 근거가 없어 허용하지 않는다.
        let mut no_id = item("고용노동부훈령");
        no_id.law_id = String::new();
        assert!(matches!(
            validate_body_xml(body(&full("훈령")).as_bytes(), spec, &no_id, "7001", true),
            XmlVerdict::ApiError(_)
        ));

        // 음성: ordin 등 다른 타깃 종류는 접두사 정규화를 적용하지 않는다.
        let ordin_spec = find_target("ordin").unwrap();
        let ordin_item = CatalogItem {
            serial: "8001".to_string(),
            body_id: None,
            law_id: "8001".to_string(),
            name: "시험조례".to_string(),
            kind: "서울특별시조례".to_string(),
            eff: "20260101".to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };
        let ordin_body = r#"<?xml version="1.0" encoding="UTF-8"?><자치법규><자치법규기본정보><자치법규일련번호>8001</자치법규일련번호><자치법규ID>8001</자치법규ID><자치법규종류>조례</자치법규종류><시행일자>20260101</시행일자></자치법규기본정보><조문><조문내용>제1조 목적</조문내용></조문></자치법규>"#;
        let verdict = validate_body_xml(ordin_body.as_bytes(), ordin_spec, &ordin_item, "8001", true);
        assert!(
            matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body kind mismatch")),
            "ordin 은 정확 일치를 유지해야 함: {verdict:?}"
        );
    }

    #[test]
    fn ordin_kind_code_allowed_only_with_identity_match() {
        // #14: ordin 카탈로그 종류는 명칭, 본문 종류는 코드라 정확 일치가
        // 성립하지 않는다. 실측된 대응표 + serial/law_id 명시 일치만 허용한다 (INV-10).
        let spec = find_target("ordin").unwrap();
        let item = |kind: &str| CatalogItem {
            serial: "8001".to_string(),
            body_id: None,
            law_id: "8001".to_string(),
            name: "시험조례".to_string(),
            kind: kind.to_string(),
            eff: "20260101".to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };
        let body = |meta: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><자치법규><자치법규기본정보>{meta}</자치법규기본정보><조문><조문내용>제1조 목적</조문내용></조문></자치법규>"#
            )
        };
        let full = |kind: &str| {
            format!(
                "<자치법규일련번호>8001</자치법규일련번호><자치법규ID>8001</자치법규ID><자치법규종류>{kind}</자치법규종류><시행일자>20260101</시행일자>"
            )
        };

        // 양성: 실측된 코드-명칭 대응 전부.
        for (code, name) in [
            ("C0001", "조례"),
            ("C0002", "규칙"),
            ("C0003", "훈령"),
            ("C0004", "예규"),
            ("C0006", "기타"),
            ("C0010", "고시"),
            ("C0011", "의회규칙"),
        ] {
            assert_eq!(
                validate_body_xml(body(&full(code)).as_bytes(), spec, &item(name), "8001", true),
                XmlVerdict::Valid,
                "{code}={name} 은 허용해야 함"
            );
        }

        // 음성: 다른 종류 코드, 모르는 코드, 명칭 본문과의 불일치는 거부한다.
        for (label, catalog_kind, body_kind) in [
            ("other_code", "조례", "C0002"),
            ("unknown_code", "조례", "C9999"),
            ("unmapped_code", "조례", "C0005"),
            ("name_mismatch", "조례", "규칙"),
        ] {
            let verdict =
                validate_body_xml(body(&full(body_kind)).as_bytes(), spec, &item(catalog_kind), "8001", true);
            assert!(
                matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body kind mismatch")),
                "{label} 은 거부해야 함: {verdict:?}"
            );
        }

        // 음성: 다른 자치법규 본문(신원 불일치·누락·혼입)은 코드가 맞아도 거부한다.
        for (label, meta) in [
            (
                "other_serial",
                "<자치법규일련번호>9999</자치법규일련번호><자치법규ID>8001</자치법규ID><자치법규종류>C0001</자치법규종류><시행일자>20260101</시행일자>",
            ),
            (
                "other_id",
                "<자치법규일련번호>8001</자치법규일련번호><자치법규ID>9999</자치법규ID><자치법규종류>C0001</자치법규종류><시행일자>20260101</시행일자>",
            ),
            (
                "missing_serial",
                "<자치법규ID>8001</자치법규ID><자치법규종류>C0001</자치법규종류><시행일자>20260101</시행일자>",
            ),
            (
                "missing_id",
                "<자치법규일련번호>8001</자치법규일련번호><자치법규종류>C0001</자치법규종류><시행일자>20260101</시행일자>",
            ),
            (
                "mixed_kind",
                "<자치법규일련번호>8001</자치법규일련번호><자치법규ID>8001</자치법규ID><자치법규종류>C0001</자치법규종류><자치법규종류>C0002</자치법규종류><시행일자>20260101</시행일자>",
            ),
        ] {
            let verdict = validate_body_xml(body(meta).as_bytes(), spec, &item("조례"), "8001", true);
            assert!(
                matches!(verdict, XmlVerdict::ApiError(_)),
                "{label} 은 거부해야 함: {verdict:?}"
            );
        }
    }

    #[test]
    fn prec_case_number_list_allowed_only_with_identity_match() {
        // #14: prec 카탈로그 사건번호는 대표번호 하나, 본문은 병합사건 목록이라
        // 정확 일치가 성립하지 않는다. 첫 토큰(대표번호) 일치 + serial 명시
        // 일치만 허용하고, 진짜 불일치는 거부한다 (INV-10).
        let spec = find_target("prec").unwrap();
        let item = |kind: &str| CatalogItem {
            serial: "7001".to_string(),
            body_id: None,
            law_id: "7001".to_string(),
            name: "시험판례".to_string(),
            kind: kind.to_string(),
            eff: "20260101".to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };
        let body = |meta: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><PrecService>{meta}<선고일자>20260101</선고일자><판례내용>판례 본문 텍스트가 충분히 존재합니다.</판례내용></PrecService>"#
            )
        };
        let full = |kind: &str| {
            format!(
                "<판례정보일련번호>7001</판례정보일련번호><사건번호>{kind}</사건번호>"
            )
        };

        // 양성: 2026-12-31 스냅샷 실패 표본 형태 전부.
        for (label, catalog_kind, body_kind) in [
            // 병합 사건번호 생략형
            ("bare_merged", "2025다218244", "2025다218244,218245"),
            ("bare_merged_many", "2026다200657", "2026다200657,200658,200659"),
            // 병합 사건번호 전체형
            ("full_merged", "2026도8892", "2026도8892,2026전도71"),
            // 본소/반소 주석
            (
                "bonso_banso",
                "2025나55476",
                "2025나55476(본소),2025나55477(반소)",
            ),
            // 병합 주석
            ("byeonghap", "2026노150", "2026노150,2026노100011(병합)"),
            (
                "bare_byeonghap",
                "2025고단2841",
                "2025고단2841,3738(병합)",
            ),
            // 단일 토큰 주석
            ("single_bunri", "2024노6885", "2024노6885(분리)"),
            ("gakbyeonghap", "2018노723", "2018노723(각병합)"),
            ("chamga", "94다53587", "94다53587,94다53594(참가)"),
            ("bansim", "92스17", "92스17,18(반심)"),
            ("case_annotation", "91초43", "91초43(91도307),44(91도307)"),
            (
                "bunri_byeonghap_annotation",
                "2010고합1152",
                "2010고합1152,2010고합1215(병합),2010고합1446-1(분리,병합)",
            ),
            ("ju_annotation", "2018노723", "2018노723(주1)"),
            ("banso_number_annotation", "2018노723", "2018노723,2018노724(반소134)"),
            ("andong_prefix", "2018노723", "(안동)2018노723,2018노724"),
            ("masan_prefix", "2018노723", "(마산)2018노723,2018노724"),
            ("seoul_central_prefix", "2018노723", "(서울중앙)2018노723,2018노724"),
            ("incheon_bukbu_prefix", "2018노723", "(인천북부)2018노723,2018노724"),
            ("yeoju_prefix", "2018노723", "(여주)2018노723,2018노724"),
            ("yeongdong_prefix", "2018노723", "(영동)2018노723,2018노724"),
            ("gimcheon_prefix", "2018노723", "(김천)2018노723,2018노724"),
            ("sangju_prefix", "2018노723", "(상주)2018노723,2018노724"),
            ("uiseong_prefix", "2018노723", "(의성)2018노723,2018노724"),
            ("yeongdeok_prefix", "2018노723", "(영덕)2018노723,2018노724"),
            ("jangheung_prefix", "2018노723", "(장흥)2018노723,2018노724"),
            (
                "bracket_subcase_token",
                "2009고합109",
                "[2009고합109,2010고합1446-1(분리,병합)](분리)",
            ),
            ("bansimpan", "2018노723", "2018노723(반심판)"),
            // 지원 괄호 접두사
            ("branch_prefix", "2025르10202", "(인천)2025르10202"),
            (
                "branch_prefix_list",
                "2020나14690",
                "(창원)2020나14690(본소),(창원)2020나14713(반소)",
            ),
            // 카탈로그가 병합 목록, 본문이 대표번호 (2026-12-31 잔여 12건 형태).
            // 카탈로그 목록 원문은 catalog.jsonl 에 남으므로 침묵 누락이 아니다.
            (
                "catalog_list",
                "2021두51973,2021두51980(병합)",
                "2021두51973",
            ),
            ("catalog_comma_only", "2021두51973,2021두51980", "2021두51973"),
            (
                "catalog_list_bare_merged",
                "2019구합77422,77439(병합),77484(병합)",
                "2019구합77422",
            ),
            // 본문이 분리·병합·범위 확장 (잔여 27건 형태).
            ("bunri_number", "2018노723", "2018노723-1(분리)"),
            (
                "bunri_merged",
                "2012고단372",
                "2012고단372-1(분리),2013고단306(병합)",
            ),
            ("range", "80다3155", "80다3155~3160"),
            ("range_dash", "83브192", "83브192-197"),
            ("range_naeji", "4285민상169", "4285민상169내지177"),
            ("trailing_comma", "83고합1053", "83고합1053,1166,1208,84고합42,"),
            // 카탈로그 오염·표기 변형 (잔여 7건 형태).
            ("catalog_gt", ">2019두58896", "2019두58896"),
            (
                "bracket_bunri_list",
                "2009고합109",
                "[2009고합109,117(병합),140(병합)](분리)",
            ),
            ("ui_bunri", "73나555-1", "73나555의1"),
            ("year_4_to_2", "1963도256-1", "63도256-1"),
            ("year_2_to_4", "62민공45", "1962민공45"),
            ("junghaesim", "2008중해심26", "중해심제2008-26호"),
            // 정확 일치 대조군
            ("exact", "2026도1", "2026도1"),
        ] {
            assert_eq!(
                validate_body_xml(
                    body(&full(body_kind)).as_bytes(),
                    spec,
                    &item(catalog_kind),
                    "7001",
                    true
                ),
                XmlVerdict::Valid,
                "{label} 은 허용해야 함"
            );
        }

        // 음성: 대표번호가 다르거나 뒤에 있거나 없으면 거부한다.
        for (label, catalog_kind, body_kind) in [
            ("other_case", "2025다218244", "2025다999999,218245"),
            (
                "representative_not_first",
                "2025다218245",
                "2025다218244,218245",
            ),
            (
                "representative_absent",
                "2025다111111",
                "2025다218244,218245",
            ),
            // 카탈로그 사건번호 자체에 괄호가 있으면 대표번호 하나로 확정할
            // 수 없어 거부한다(목록 표기를 단일 번호로 오인 방지).
            ("catalog_paren", "2025다(가)1", "2025다(가)1,2025다2"),
            // 닫는 괄호만 있는 카탈로그도 같은 가드가 거부해야 한다.
            ("catalog_close_paren", "2025다가1)", "2025다가1),2025다2"),
            // 동등성을 확정할 수 없는 잔여 2건 형태는 거부한다. fetcher 의
            // 반복 증거 규칙이 명시 unavailable 로 기록한다.
            ("catalog_garbage", "대법원", "2008다72318"),
            ("different_number", "92누1", "92누3120"),
            // 숫자만 이어 붙은 확장은 다른 사건번호다.
            ("digit_extension", "2013고합447", "2013고합4470"),
            // 빈 토큰이 중간에 있으면 목록 손상이다(끝 쉼표 하나만 허용).
            ("empty_middle_token", "2025다1", "2025다1,,2025다2"),
            // 카탈로그 목록 뒤 토큰이 사건번호 형태가 아니면 거부한다.
            ("catalog_list_garbage", "2021두51973,대법원", "2021두51973"),
            // 연도 변형은 끝 2자리가 같아야 한다.
            ("year_mismatch", "1963도256-1", "64도256-1"),
            // 의N 변형은 분리 번호가 같아야 한다.
            ("ui_mismatch", "73나555-1", "73나555의2"),
            // 괄호 역순·(분리) 뒤 무구분자 한글·순수숫자 > 오염·법원명 대괄호 목록은 거부한다.
            ("inverted_paren", "2018노723", "2018노723-1)분리("),
            ("bunri_trailing_hangul", "2018노723", "2018노723(분리)대법원"),
            ("gt_pure_digits", ">12345", "12345"),
            ("bracket_court_name", "대법원", "[대법원,117](분리)"),
            ("bunri_trailing_after_number", "2018노723", "2018노723-1(분리)대법원"),
            ("merged_trailing_hangul", "2018노723", "2018노723,2018노724(병합)대법원"),
            ("range_trailing_hangul", "80다3155", "80다3155~3160대법원"),
            ("bracket_pure_digit_want", "12345", "[12345,117](분리)"),
            ("standalone_annotation_in_list", "2018노723", "2018노723,(병합)"),
            ("annotation_prefix_number", "2018노723", "2018노723,(분리)2018노724"),
            ("double_annotation", "2018노723", "2018노723(분리)(병합)"),
            ("bunri_prefix_first", "2018노723", "(분리)2018노723"),
            ("byeonghap_prefix_first", "2018노723", "(병합)2018노723"),
            ("arbitrary_prefix_first", "2018노723", "(아무거나)2018노723"),
            ("bunri_prefix_list", "2018노723", "(분리)2018노723,2018노724"),
            ("broken_annotation", "2018노723", "2018노723(분)리)"),
            ("broken_annotation_list", "2018노723", "2018노723,2018노724(분)리)"),
            ("english_annotation", "2018노723", "2018노723(ERROR: wrong)"),
            ("broken_bracket_annotation", "2018노723", "[2018노723,117(분)리)](분리)"),
            ("arbitrary_annotation", "2018노723", "2018노723(아무거나)"),
            ("court_annotation", "2018노723", "2018노723(대법원)"),
            ("single_syllable_annotation", "2018노723", "2018노723(가)"),
            ("bunri_jung_prefix", "2018노723", "(분리중)2018노723"),
            ("byeonghap_hu_prefix", "2018노723", "(병합후)2018노723"),
            ("english_prefix", "2018노723", "(ab)2018노723"),
            ("digit_prefix", "2018노723", "(12)2018노723"),
            ("bonso_prefix", "2018노723", "(본소)2018노723"),
            ("banso_prefix", "2018노723", "(반소)2018노723"),
            ("gakbyeonghap_prefix", "2018노723", "(각병합)2018노723"),
            ("arbitrary_region_prefix", "2018노723", "(아무)2018노723"),
            ("ganada_prefix", "2018노723", "(가나다)2018노723"),
            ("court_prefix", "2018노723", "(대법원)2018노723"),
            ("gakbyeong_prefix", "2018노723", "(각병)2018노723"),
            ("gabunri_prefix", "2018노723", "(가분리)2018노723"),
            ("pure_digit_annotation", "2018노723", "2018노723(12345)"),
            ("double_dash_suffix", "4287민상383", "4287민상383-384-384"),
            ("range_dash_suffix", "80다3155", "80다3155~3160-1"),
            ("partial_region_prefix", "2018노723", "(창원시)2018노723"),
            ("partial_central_prefix", "2018노723", "(서울중앙시)2018노723"),
            ("province_prefix", "2018노723", "(경기)2018노723"),
            ("yongin_prefix", "2018노723", "(용인)2018노723"),
            ("seogwipo_prefix", "2018노723", "(서귀포)2018노723"),
            ("bonso_digit_annotation", "2018노723", "2018노723(본소1)"),
            ("byeonghap_digit_annotation", "2018노723", "2018노723(병합1)"),
            ("bunri_digit_annotation", "2018노723", "2018노723(분리1)"),
            ("one_digit_year_annotation", "2018노723", "2018노723(1도307)"),
            ("arbitrary_digit_annotation", "2018노723", "2018노723(아무거나999)"),
            (
                "arbitrary_comma_annotation",
                "2010고합1152",
                "2010고합1152,2010고합1446-1(아무,거나)",
            ),
        ] {
            let verdict = validate_body_xml(
                body(&full(body_kind)).as_bytes(),
                spec,
                &item(catalog_kind),
                "7001",
                true,
            );
            assert!(
                matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body kind mismatch")),
                "{label} 은 거부해야 함: {verdict:?}"
            );
        }

        // 음성: 다른 판례 본문(serial 불일치·누락·혼입)은 목록이 맞아도 거부한다.
        for (label, meta) in [
            (
                "other_serial",
                "<판례정보일련번호>9999</판례정보일련번호><사건번호>2025다218244,218245</사건번호>",
            ),
            (
                "missing_serial",
                "<사건번호>2025다218244,218245</사건번호>",
            ),
            (
                "mixed_serial",
                "<판례정보일련번호>7001</판례정보일련번호><판례정보일련번호>9999</판례정보일련번호><사건번호>2025다218244,218245</사건번호>",
            ),
            (
                "mixed_kind",
                "<판례정보일련번호>7001</판례정보일련번호><사건번호>2025다218244,218245</사건번호><사건번호>2025다999999</사건번호>",
            ),
        ] {
            let verdict = validate_body_xml(
                body(meta).as_bytes(),
                spec,
                &item("2025다218244"),
                "7001",
                true,
            );
            assert!(
                matches!(verdict, XmlVerdict::ApiError(_)),
                "{label} 은 거부해야 함: {verdict:?}"
            );
        }

        // 음성: detc 등 다른 타깃 사건번호는 목록 정규화를 적용하지 않는다.
        let detc_spec = find_target("detc").unwrap();
        let mut detc_item = item("2026헌마1");
        detc_item.serial = "7002".to_string();
        detc_item.law_id = "7002".to_string();
        let detc_body = r#"<?xml version="1.0" encoding="UTF-8"?><DetcService><헌재결정례일련번호>7002</헌재결정례일련번호><사건번호>2026헌마1,2026헌마2</사건번호><종국일자>20260101</종국일자><전문>결정 전문 텍스트가 충분히 존재합니다.</전문></DetcService>"#;
        let verdict = validate_body_xml(detc_body.as_bytes(), detc_spec, &detc_item, "7002", true);
        assert!(
            matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body kind mismatch")),
            "detc 는 정확 일치를 유지해야 함: {verdict:?}"
        );

        // 직접 호출 경로에서도 serial 태그가 없으면 동등성을 허용하지 않는다.
        let mut fields: HashMap<String, Vec<String>> = HashMap::new();
        fields.insert(
            "사건번호".to_string(),
            vec!["2018노723-1(분리)".to_string()],
        );
        assert!(!prec_case_number_list_allowed(
            spec,
            &fields,
            &item("2018노723"),
            "7001",
            "2018노723",
            "2018노723-1(분리)",
        ));
        fields.insert(
            "판례정보일련번호".to_string(),
            vec!["7001".to_string()],
        );
        assert!(prec_case_number_list_allowed(
            spec,
            &fields,
            &item("2018노723"),
            "7001",
            "2018노723",
            "2018노723-1(분리)",
        ));
    }

    #[test]
    fn prec_dangi_date_allowed_only_with_identity_match() {
        // #14: 1961년 이전 prec 본문 선고일자는 단기 연도(서기+2333)라
        // 카탈로그 서기 날짜와 정확 일치가 성립하지 않는다. serial 명시
        // 일치 + 월·일 동일만 허용하고, 나머지는 거부한다 (INV-10).
        let spec = find_target("prec").unwrap();
        let item = |eff: &str| CatalogItem {
            serial: "7001".to_string(),
            body_id: None,
            law_id: "7001".to_string(),
            name: "시험판례".to_string(),
            kind: "1955다1".to_string(),
            eff: eff.to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };
        let body = |meta: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><PrecService>{meta}<사건번호>1955다1</사건번호><판례내용>판례 본문 텍스트가 충분히 존재합니다.</판례내용></PrecService>"#
            )
        };
        let full = |date: &str| {
            format!("<판례정보일련번호>7001</판례정보일련번호><선고일자>{date}</선고일자>")
        };

        // 양성: 실측 형태(카탈로그 1951~1960, 본문 +2333년, 월·일 동일)와
        // 하한·상한 경계(1900년·1961년), 정확 일치 대조군.
        for (label, eff, body_date) in [
            ("dangi_boundary_1900", "19000101", "42330101"),
            ("dangi_1960", "19601228", "42931228"),
            ("dangi_1951", "19511231", "42841231"),
            ("dangi_boundary_1961", "19611231", "42941231"),
            ("exact", "19551228", "19551228"),
            ("exact_pre_1900", "18991231", "18991231"),
        ] {
            assert_eq!(
                validate_body_xml(body(&full(body_date)).as_bytes(), spec, &item(eff), "7001", true),
                XmlVerdict::Valid,
                "{label} 은 허용해야 함"
            );
        }

        // 음성: 단기 변환이 아닌 날짜 차이와 단기 하한(1900년) 미만은 전부 거부한다.
        for (label, eff, body_date) in [
            ("before_1900_boundary", "18991231", "42321231"),
            ("before_1900_early", "18660101", "41990101"),
            ("after_1961", "19620101", "42950101"),
            ("different_day", "19601228", "42931229"),
            ("different_month", "19601228", "42931128"),
            ("wrong_offset", "19601228", "42921228"),
            ("invalid_catalog_date", "19590230", "42920230"),
        ] {
            let verdict =
                validate_body_xml(body(&full(body_date)).as_bytes(), spec, &item(eff), "7001", true);
            assert!(
                matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body date mismatch")),
                "{label} 은 거부해야 함: {verdict:?}"
            );
        }

        // 음성: 다른 판례 본문(serial 불일치·누락·혼입)과 날짜 값 혼입은
        // 단기 형태가 맞아도 거부한다.
        for (label, meta) in [
            (
                "other_serial",
                "<판례정보일련번호>9999</판례정보일련번호><선고일자>42931228</선고일자>",
            ),
            ("missing_serial", "<선고일자>42931228</선고일자>"),
            (
                "mixed_serial",
                "<판례정보일련번호>7001</판례정보일련번호><판례정보일련번호>9999</판례정보일련번호><선고일자>42931228</선고일자>",
            ),
            (
                "mixed_date",
                "<판례정보일련번호>7001</판례정보일련번호><선고일자>42931228</선고일자><선고일자>19601228</선고일자>",
            ),
        ] {
            let verdict =
                validate_body_xml(body(meta).as_bytes(), spec, &item("19601228"), "7001", true);
            assert!(
                matches!(verdict, XmlVerdict::ApiError(_)),
                "{label} 은 거부해야 함: {verdict:?}"
            );
        }
    }

    /// #118 validNB-2: 단기(檀紀, 서기+2333) 날짜 허용은 `prec` 타깃 전용이다.
    /// 다른 타깃(`detc`)은 정확 일치를 유지해야 하므로 같은 날짜쌍
    /// (카탈로그 19511231 / 본문 42841231)도 거부해야 한다 (INV-10).
    ///
    /// 본문에 `<판례정보일련번호>` 를 넣는 이유: 단기 허용의 신원 조건이
    /// `<판례정보일련번호>`/`<판례일련번호>` 존재이므로 그 태그가 없으면 타깃
    /// 가드(`spec.dir_name != "prec"`)가 발동하기 전에 신원 검사에서 이미 거부
    /// 되어 가드 제거가 관측되지 않는다. `<헌재결정례일련번호>` 는 `detc` 필수
    /// 신원 태그다.
    #[test]
    fn dangi_date_tolerance_is_prec_only() {
        let item = CatalogItem {
            serial: "7002".to_string(),
            body_id: None,
            law_id: "7002".to_string(),
            name: "시험결정례".to_string(),
            kind: "2026헌마1".to_string(),
            eff: "19511231".to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };

        // 음성: `detc` 는 단기 환원을 적용하지 않는다.
        let detc_spec = find_target("detc").unwrap();
        let detc_body = r#"<?xml version="1.0" encoding="UTF-8"?><DetcService><헌재결정례일련번호>7002</헌재결정례일련번호><판례정보일련번호>7002</판례정보일련번호><사건번호>2026헌마1</사건번호><종국일자>42841231</종국일자><전문>결정 전문 텍스트가 충분히 존재합니다.</전문></DetcService>"#;
        let verdict = validate_body_xml(detc_body.as_bytes(), detc_spec, &item, "7002", true);
        assert!(
            matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body date mismatch")),
            "detc 단기 날짜쌍은 거부해야 함: {verdict:?}"
        );

        // 양성 대조군: 같은 날짜쌍·같은 신원 태그는 `prec` 에서만 허용된다.
        let prec_spec = find_target("prec").unwrap();
        let prec_item = CatalogItem {
            serial: "7001".to_string(),
            law_id: "7001".to_string(),
            name: "시험판례".to_string(),
            kind: "1955다1".to_string(),
            ..item.clone()
        };
        let prec_body = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>7001</판례정보일련번호><사건번호>1955다1</사건번호><선고일자>42841231</선고일자><판례내용>판례 본문 텍스트가 충분히 존재합니다.</판례내용></PrecService>"#;
        assert_eq!(
            validate_body_xml(prec_body.as_bytes(), prec_spec, &prec_item, "7001", true),
            XmlVerdict::Valid,
            "prec 단기 날짜쌍은 허용해야 함"
        );
    }

    #[test]
    fn validate_xml_rejects_unescape_errors_and_duplicate_attributes() {
        // 미정의 엔티티를 버리면 손상 본문이 통과한다 (#767)
        let bad_entity = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>7001</판례정보일련번호><판례내용>손상 &undefined; 본문입니다 충분히 깁니다</판례내용></PrecService>"#;
        assert!(
            matches!(validate_xml(bad_entity.as_bytes()), XmlVerdict::Invalid(_)),
            "미정의 엔티티는 Invalid 여야 함"
        );

        let bad_attr_entity = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService id="&undefined;"><판례정보일련번호>7001</판례정보일련번호><판례내용>본문 텍스트가 충분히 깁니다</판례내용></PrecService>"#;
        assert!(
            matches!(validate_xml(bad_attr_entity.as_bytes()), XmlVerdict::Invalid(_)),
            "속성 값의 미정의 엔티티도 Invalid 여야 함"
        );

        let dup_attr = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService id="1" id="2"><판례정보일련번호>7001</판례정보일련번호><판례내용>본문 텍스트가 충분히 깁니다</판례내용></PrecService>"#;
        assert!(
            matches!(validate_xml(dup_attr.as_bytes()), XmlVerdict::Invalid(_)),
            "중복 속성은 Invalid 여야 함"
        );
    }

    #[test]
    fn validate_xml_char_refs_require_xml_char() {
        // INV-10 음성: XML 1.0 Char 범위 밖 문자 참조는 거부한다.
        // (nts.rs resolve_general_ref 와 같은 판정이어야 한다.)
        for bad_ref in ["&#1;", "&#xFFFE;", "&#xD800;"] {
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>7001</판례정보일련번호><판례내용>손상 {bad_ref} 본문입니다 충분히 깁니다</판례내용></PrecService>"#
            );
            assert!(
                matches!(validate_xml(xml.as_bytes()), XmlVerdict::Invalid(_)),
                "비-XML 문자 참조 {bad_ref} 는 Invalid 여야 함"
            );
        }

        // INV-10 음성 유지: 미정의 엔티티도 계속 거부한다.
        let undefined = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>7001</판례정보일련번호><판례내용>손상 &undefined; 본문입니다 충분히 깁니다</판례내용></PrecService>"#;
        assert!(
            matches!(validate_xml(undefined.as_bytes()), XmlVerdict::Invalid(_)),
            "미정의 엔티티는 Invalid 여야 함"
        );

        // INV-10 양성: XML Char 문자 참조와 정의된 엔티티는 허용한다.
        for good_ref in ["&#65;", "&#xAC00;", "&amp;", "&lt;", "&gt;", "&quot;", "&apos;"] {
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>7001</판례정보일련번호><판례내용>정상 {good_ref} 본문입니다 충분히 깁니다</판례내용></PrecService>"#
            );
            assert_eq!(
                validate_xml(xml.as_bytes()),
                XmlVerdict::Valid,
                "정상 참조 {good_ref} 는 Valid 여야 함"
            );
        }
    }

    #[test]
    fn deep_body_message_text_is_not_an_error() {
        let prec_spec = find_target("prec").unwrap();
        let item = CatalogItem {
            serial: "7001".to_string(),
            body_id: None,
            law_id: "7001".to_string(),
            name: String::new(),
            kind: String::new(),
            eff: String::new(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        };

        // 본문 안의 <msg>인증…</msg> 같은 정상 텍스트를 오류로 오판하지 않는다 (#767)
        let normal = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>7001</판례정보일련번호><판례내용><문단><하위><msg>인증 정보를 확인했습니다</msg></하위></문단></판례내용></PrecService>"#;
        assert_eq!(
            validate_body_xml(normal.as_bytes(), prec_spec, &item, "7001", false),
            XmlVerdict::Valid
        );

        // 깊은 곳이라도 인증 실패를 확실히 가리키는 말은 오류로 잡는다 (#767)
        let deep_error = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>7001</판례정보일련번호><판례내용><문단><하위><msg>사용자 정보 검증에 실패하였습니다</msg></하위></문단></판례내용></PrecService>"#;
        assert!(
            matches!(validate_xml(deep_error.as_bytes()), XmlVerdict::ApiError(_)),
            "깊은 곳의 인증 실패는 ApiError 여야 함"
        );
    }

    #[test]
    fn redaction_covers_bracket_encoded_json_and_userinfo_forms() {
        for raw in [
            "[OC=secret_value_1]",
            "OC%3Dsecret_value_2&type=XML",
            r#"{"OC":"secret_value_3"}"#,
            "OC: secret_value_4",
            "line1\nOC=secret_value_5\ntarget=law",
            "https%3A%2F%2Fexample.test%2FDRF%2FlawSearch.do%3FOC%3Dsecret_value_6%26ntstDcmId%3D99",
            "{'OC': 'secret_value_7'}",
            "https://user:pw_secret@example.test/DRF/lawSearch.do",
        ] {
            let red = redact_oc(raw);
            for leaked in [
                "secret_value_1",
                "secret_value_2",
                "secret_value_3",
                "secret_value_4",
                "secret_value_5",
                "secret_value_6",
                "secret_value_7",
                "pw_secret",
            ] {
                assert!(!red.contains(leaked), "'{raw}' redacted to '{red}' still leaks {leaked}");
            }
        }
        assert!(
            redact_oc("https%3A%2F%2Fexample.test%3FOC%3Dsecret_value_6%26ntstDcmId%3D99")
                .contains("ntstDcmId%3D99"),
            "trailing encoded query params must be preserved"
        );
        assert_eq!(redact_oc("doc=123&loc=456"), "doc=123&loc=456");

        let raw_list = r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><law><법령상세링크><![CDATA[/DRF/lawService.do?OC=raw_list_secret&target=law&MST=1]]></법령상세링크></law></LawSearch>"#.as_bytes();
        let cleaned = String::from_utf8(redact_list_xml_bytes(raw_list)).unwrap();
        assert!(!cleaned.contains("raw_list_secret"), "{cleaned}");
        assert!(cleaned.contains("MST=1]]>"), "{cleaned}");

        // 비UTF-8(EUC-KR 흉내) 목록도 OC 값만 가리고 나머지 바이트는 그대로 둔다.
        let mut euckr: Vec<u8> = Vec::new();
        euckr.extend_from_slice(
            b"<?xml version=\"1.0\" encoding=\"EUC-KR\"?><LawSearch><law><name>",
        );
        euckr.extend_from_slice(&[0xB9, 0xFD, 0xB7, 0xC9]); // EUC-KR 바이트열
        euckr.extend_from_slice(
            b"</name><link>/DRF/lawService.do?OC=euckr_secret&amp;MST=2</link><link2>%3Foc%3Denc_secret%26target=law</link2></law></LawSearch>",
        );
        let cleaned = redact_list_xml_bytes(&euckr);
        let text = String::from_utf8_lossy(&cleaned);
        assert!(!text.contains("euckr_secret"), "{text}");
        assert!(!text.contains("enc_secret"), "{text}");
        assert!(text.contains("MST=2"), "{text}");
        assert!(text.contains("%26target=law"), "{text}");
        assert!(
            cleaned.windows(4).any(|w| w == [0xB9, 0xFD, 0xB7, 0xC9]),
            "non-UTF-8 bytes outside the OC value must be preserved"
        );
    }

    #[test]
    fn detail_link_is_redacted_when_parsed() {
        let spec = find_target("ntsCgmExpc").unwrap();
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?><CgmExpc><totalCnt>1</totalCnt><cgmExpc><법령해석일련번호>2001</법령해석일련번호><안건명>C</안건명><안건번호>질의-1</안건번호><법령해석상세링크>https://taxlaw.nts.go.kr/qt/USEQTA002P.do?OC=list_secret&amp;ntstDcmId=010000000000053861</법령해석상세링크></cgmExpc></CgmExpc>"#;
        let (_, items) = parse_list_page(xml.as_bytes(), spec).unwrap();
        let link = items[0].detail_link.as_deref().unwrap_or_default();
        assert!(!link.contains("list_secret"), "detail_link leaked OC: {link}");
        assert!(link.contains("ntstDcmId=010000000000053861"));
    }

    #[test]
    fn rejects_multiple_xml_roots_and_path_traversal_serials() {
        // 1) 다중 루트 요소 및 루트 외 텍스트는 Invalid 로 거부되어야 함 (#635)
        let two_roots = br#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>1</totalCnt></LawSearch><Extra><x>1</x></Extra>"#;
        assert!(
            matches!(validate_xml(two_roots), XmlVerdict::Invalid(_)),
            "루트가 두 개인 XML 은 Invalid 여야 함"
        );
        let stray_text = br#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>1</totalCnt></LawSearch>stray"#;
        assert!(
            matches!(validate_xml(stray_text), XmlVerdict::Invalid(_)),
            "루트 바깥 비공백 텍스트는 Invalid 여야 함"
        );

        // 2) ../ 포함 serial 은 is_safe_serial / safe_body_path / parse_list_page 모두 거부해야 함 (#635)
        assert!(!is_safe_serial("../escape"));
        assert!(!is_safe_serial(".."));
        assert!(!is_safe_serial("."));
        assert!(!is_safe_serial("a/b"));
        assert!(!is_safe_serial(r"a\b"));
        assert!(is_safe_serial("253527_20270101"));
        assert!(safe_body_path(std::path::Path::new("/tmp/body"), "../escape").is_err());

        let law_spec = find_target("law").unwrap();
        let traversal_list = r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>1</totalCnt><law><법령일련번호>../escape</법령일련번호><법령ID>001234</법령ID><법령명한글>시험법</법령명한글></law></LawSearch>"#;
        assert!(
            parse_list_page(traversal_list.as_bytes(), law_spec).is_err(),
            "../ 포함 목록 serial 은 거부되어야 함"
        );
        let multi_root_list = r#"<?xml version="1.0" encoding="UTF-8"?><LawSearch><totalCnt>1</totalCnt><law><법령일련번호>100</법령일련번호></law></LawSearch><Extra/>"#;
        assert!(
            parse_list_page(multi_root_list.as_bytes(), law_spec).is_err(),
            "다중 루트 목록 XML 은 거부되어야 함"
        );
    }

    fn item_119(serial: &str, law_id: &str, kind: &str, eff: &str) -> CatalogItem {
        CatalogItem {
            serial: serial.to_string(),
            body_id: None,
            law_id: law_id.to_string(),
            name: "시험 문서".to_string(),
            kind: kind.to_string(),
            eff: eff.to_string(),
            source: None,
            detail_link: None,
            org_name: None,
            org_code: None,
            evt_kind: None,
            evt_kind_code: None,
        }
    }

    #[test]
    fn committee_alt_date_allowed_only_with_alt_field_and_identity() {
        // #119: ftc/ppc 목록 eff 는 본문 대체 날짜 필드(ftc=결정일자, ppc=의결연월일)와
        // 일치하고 검증은 의결일자와 비교해 왔다. 대체 필드 정확 일치 + 결정문일련번호
        // 일치 + 의결일자 해석 가능일 때만 허용한다 (INV-10).
        let ftc = find_target("ftc").unwrap();
        let ppc = find_target("ppc").unwrap();
        let decc = find_target("decc").unwrap();
        let item = item_119("9001", "", "", "20260601");
        let ftc_body = |decided: &str, decision: &str, serial: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><FtcService><결정문일련번호>{serial}</결정문일련번호><의결일자>{decided}</의결일자><결정일자>{decision}</결정일자><사건명>시험 건</사건명><주문>주문 내용입니다.</주문></FtcService>"#
            )
        };

        // 양성: 의결일자(20260101) != eff, 결정일자(20260601) == eff, 신원 일치.
        let ok = ftc_body("20260101", "20260601", "9001");
        assert_eq!(
            validate_body_xml(ok.as_bytes(), ftc, &item, "9001", true),
            XmlVerdict::Valid
        );
        // 양성: 출처 미확인 캐시(require_xml_date)에도 대체 필드 정확 일치+신원이
        // 검증 가능한 날짜 근거이므로 허용한다.
        assert_eq!(
            validate_body_xml_with_date_policy(ok.as_bytes(), ftc, &item, "9001", true, true),
            XmlVerdict::Valid
        );
        // 양성 대조: 의결일자 == eff 인 기존 정확 일치는 그대로 통과한다.
        assert_eq!(
            validate_body_xml(
                ftc_body("20260601", "20260601", "9001").as_bytes(),
                ftc,
                &item,
                "9001",
                true
            ),
            XmlVerdict::Valid
        );

        // 음성: 대체 필드 불일치.
        for (label, body) in [
            ("alt_mismatch", ftc_body("20260101", "20260102", "9001")),
            (
                "alt_mixed",
                r#"<?xml version="1.0" encoding="UTF-8"?><FtcService><결정문일련번호>9001</결정문일련번호><의결일자>20260101</의결일자><결정일자>20260601</결정일자><결정일자>20250101</결정일자><주문>주문 내용입니다.</주문></FtcService>"#.to_string(),
            ),
            (
                "decided_unparseable_mixed",
                r#"<?xml version="1.0" encoding="UTF-8"?><FtcService><결정문일련번호>9001</결정문일련번호><의결일자>20260101</의결일자><의결일자>미정</의결일자><결정일자>20260601</결정일자><주문>주문 내용입니다.</주문></FtcService>"#.to_string(),
            ),
            (
                "missing_alt_tag",
                r#"<?xml version="1.0" encoding="UTF-8"?><FtcService><결정문일련번호>9001</결정문일련번호><의결일자>20260101</의결일자><주문>주문 내용입니다.</주문></FtcService>"#.to_string(),
            ),
            (
                "alt_not_calendar_date",
                ftc_body("20260101", "20260230", "9001"),
            ),
        ] {
            let verdict = validate_body_xml(body.as_bytes(), ftc, &item, "9001", true);
            assert!(
                matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body date mismatch")),
                "{label} 은 거부되어야 함: {verdict:?}"
            );
        }

        // 음성: 신원(결정문일련번호) 불일치는 본문 serial 대조에서 거부된다.
        let wrong_serial = ftc_body("20260101", "20260601", "9999");
        assert!(matches!(
            validate_body_xml(wrong_serial.as_bytes(), ftc, &item, "9001", true),
            XmlVerdict::ApiError(_)
        ));

        // 함수 직접 단위 테스트: 신원 태그 없음·불일치·다른 위원회는 허용하지 않는다.
        let mut fields: HashMap<String, Vec<String>> = HashMap::new();
        fields.insert("의결일자".to_string(), vec!["20260101".to_string()]);
        fields.insert("결정일자".to_string(), vec!["20260601".to_string()]);
        assert!(
            !committee_alt_date_allowed(ftc, &fields, &item, "9001", "20260601"),
            "결정문일련번호 태그가 없으면 허용하지 않는다"
        );
        fields.insert("결정문일련번호".to_string(), vec!["9999".to_string()]);
        assert!(
            !committee_alt_date_allowed(ftc, &fields, &item, "9001", "20260601"),
            "결정문일련번호 불일치는 허용하지 않는다"
        );
        fields.insert("결정문일련번호".to_string(), vec!["9001".to_string()]);
        assert!(committee_alt_date_allowed(ftc, &fields, &item, "9001", "20260601"));
        assert!(
            !committee_alt_date_allowed(decc, &fields, &item, "9001", "20260601"),
            "ftc/ppc 외 타깃은 대체 날짜를 허용하지 않는다"
        );

        // ppc 대체 태그는 의결연월일이다.
        let ppc_item = item_119("9101", "", "", "20260615");
        let ppc_body = |decided: &str, ym: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><PpcService><결정문일련번호>9101</결정문일련번호><의결일자>{decided}</의결일자><의결연월일>{ym}</의결연월일><사건명>시험 건</사건명><주문>주문 내용입니다.</주문></PpcService>"#
            )
        };
        assert_eq!(
            validate_body_xml(
                ppc_body("20260101", "20260615").as_bytes(),
                ppc,
                &ppc_item,
                "9101",
                true
            ),
            XmlVerdict::Valid
        );
        let ppc_mismatch = validate_body_xml(
            ppc_body("20260101", "20260616").as_bytes(),
            ppc,
            &ppc_item,
            "9101",
            true,
        );
        assert!(
            matches!(&ppc_mismatch, XmlVerdict::ApiError(m) if m.contains("body date mismatch")),
            "ppc 대체 필드 불일치는 거부: {ppc_mismatch:?}"
        );

        // 음성: 다른 위원회(decc)는 결정일자가 eff 와 같아도 대체 허용이 없다.
        let decc_item = item_119("9002", "", "", "20260601");
        let decc_body = r#"<?xml version="1.0" encoding="UTF-8"?><DeccService><행정심판례일련번호>9002</행정심판례일련번호><의결일자>20260101</의결일자><결정일자>20260601</결정일자><재결요지>재결 요지입니다.</재결요지></DeccService>"#;
        let decc_verdict = validate_body_xml(decc_body.as_bytes(), decc, &decc_item, "9002", true);
        assert!(
            matches!(&decc_verdict, XmlVerdict::ApiError(m) if m.contains("body date mismatch")),
            "decc 는 정확 일치를 유지해야 함: {decc_verdict:?}"
        );
    }

    /// #122 (validNB 2): ftc/ppc 대체 날짜 허용은 본문 `의결일자` 가 전부 실제
    /// 달력 날짜일 때만 성립한다 (INV-06, INV-10). 8자리 숫자이기만 한 비달력 값
    /// (예: 20260230)은 거부한다.
    #[test]
    fn issue_122_committee_alt_date_requires_calendar_valid_decided_date() {
        let ftc = find_target("ftc").unwrap();
        let item = item_119("9001", "", "", "20260601");
        let ftc_body = |decided: &str, decision: &str, serial: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><FtcService><결정문일련번호>{serial}</결정문일련번호><의결일자>{decided}</의결일자><결정일자>{decision}</결정일자><사건명>시험 건</사건명><주문>주문 내용입니다.</주문></FtcService>"#
            )
        };

        // 양성 대조: 실제 달력 날짜(평년 2월 28일·윤년 2월 29일·12월 31일)는 허용된다.
        for decided in ["20260101", "20260228", "20240229", "20261231"] {
            assert_eq!(
                validate_body_xml(
                    ftc_body(decided, "20260601", "9001").as_bytes(),
                    ftc,
                    &item,
                    "9001",
                    true
                ),
                XmlVerdict::Valid,
                "양성 대조: 의결일자 {decided}"
            );
        }
        // 음성: 8자리여도 달력에 없는 날짜(비윤년 2월 29일·2월 30일·13월·0월·4월 31일)는
        // 거부한다.
        for decided in ["20260230", "20260229", "20261301", "20260010", "20260431"] {
            let verdict = validate_body_xml(
                ftc_body(decided, "20260601", "9001").as_bytes(),
                ftc,
                &item,
                "9001",
                true,
            );
            assert!(
                matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body date mismatch")),
                "음성 대조: 비달력 의결일자 {decided} 는 거부되어야 함: {verdict:?}"
            );
        }

        // 함수 직접 대조.
        let mut fields: HashMap<String, Vec<String>> = HashMap::new();
        fields.insert("결정일자".to_string(), vec!["20260601".to_string()]);
        fields.insert("결정문일련번호".to_string(), vec!["9001".to_string()]);
        fields.insert("의결일자".to_string(), vec!["20240229".to_string()]);
        assert!(committee_alt_date_allowed(
            ftc,
            &fields,
            &item,
            "9001",
            "20260601"
        ));
        fields.insert("의결일자".to_string(), vec!["20260230".to_string()]);
        assert!(!committee_alt_date_allowed(
            ftc,
            &fields,
            &item,
            "9001",
            "20260601"
        ));
        // 음성: 정상 값과 비달력 값이 섞여도 거부한다.
        fields.insert(
            "의결일자".to_string(),
            vec!["20260101".to_string(), "20250229".to_string()],
        );
        assert!(!committee_alt_date_allowed(
            ftc,
            &fields,
            &item,
            "9001",
            "20260601"
        ));
    }

    #[test]
    fn bai_pvcs_bare_ampersand_repair_requires_valid_repaired_body_and_identity() {
        // #119: baiPvcs 본문 텍스트 구간의 bare `&`(R&D 등)만 이스케이프해 재파싱하고
        // 신원·날짜·종류 전건 대조(check_meta=true)를 통과할 때만 수리본을 돌려준다 (INV-10).
        let spec = find_target("baiPvcs").unwrap();
        let item = item_119("5001", "5001", "제2026-1호", "20260101");
        let body = |serial: &str, text: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><BaiPvcsService><감사원사전컨설팅의견서일련번호>{serial}</감사원사전컨설팅의견서일련번호><회신일자>20260101</회신일자><의견서명>시험 의견서</의견서명><내용>{text}</내용></BaiPvcsService>"#
            )
        };

        // 양성: 텍스트 구간의 R&D 와 & 를 &amp; 로 바꾸면 신원·날짜 대조를 통과한다.
        let raw = body("5001", "R&D 사업 & 추진 계획");
        assert!(matches!(validate_xml(raw.as_bytes()), XmlVerdict::Invalid(_)));
        let repaired = repair_bai_pvcs_body(raw.as_bytes(), spec, &item, "5001")
            .expect("이스케이프 후 신원 일치 수리본이 나와야 함");
        let text = String::from_utf8(repaired.clone()).unwrap();
        assert!(text.contains("R&amp;D 사업 &amp; 추진 계획"), "{text}");
        assert_eq!(
            validate_body_xml(&repaired, spec, &item, "5001", true),
            XmlVerdict::Valid
        );

        // 음성: serial 불일치.
        assert!(
            repair_bai_pvcs_body(body("9999", "R&D 사업").as_bytes(), spec, &item, "5001")
                .is_none()
        );
        // 음성: 다른 타깃에는 적용하지 않는다.
        let law = find_target("law").unwrap();
        assert!(repair_bai_pvcs_body(raw.as_bytes(), law, &item, "5001").is_none());
        // 음성: 태그 닫힘 불일치처럼 bare & 가 아닌 ill-formed 는 수리하지 않는다.
        let broken = body("5001", "R&D 사업").replace("</내용>", "</다른태그>");
        assert!(repair_bai_pvcs_body(broken.as_bytes(), spec, &item, "5001").is_none());
        // 음성: bare & 외에 날짜 불일치가 있으면 수리본도 Valid 가 아니다.
        let bad_date = body("5001", "R&D 사업").replace("20260101", "20250101");
        assert!(repair_bai_pvcs_body(bad_date.as_bytes(), spec, &item, "5001").is_none());
        // 음성: 바꿀 bare & 가 없으면(정상 엔티티·CDATA) 수리본이 없다.
        assert!(repair_bai_pvcs_body(body("5001", "R&amp;D 사업").as_bytes(), spec, &item, "5001").is_none());
        assert!(repair_bai_pvcs_body(
            body("5001", "<![CDATA[R&D 사업]]>").as_bytes(),
            spec,
            &item,
            "5001"
        )
        .is_none());
    }

    #[test]
    fn escape_bare_ampersands_touches_only_text_segments() {
        // CDATA 안의 & 는 정상 XML 이므로 바꿀 것이 없다.
        let cdata = r#"<?xml version="1.0" encoding="UTF-8"?><BaiPvcsService><내용><![CDATA[R&D <x> & y]]></내용></BaiPvcsService>"#;
        assert!(escape_bare_ampersands(cdata.as_bytes()).is_none());
        // 정상 엔티티/문자 참조만 있으면 바꿀 것이 없다.
        let ok = r#"<?xml version="1.0" encoding="UTF-8"?><BaiPvcsService><내용>R&amp;D &lt;x&gt; &quot;a&quot; &apos;b&apos; &#38; &#x26;</내용></BaiPvcsService>"#;
        assert!(escape_bare_ampersands(ok.as_bytes()).is_none());
        // 텍스트 구간의 bare & 만 &amp; 로 바꾸고 CDATA·주석·PI·태그(속성 포함)는 원문 그대로 둔다.
        let mixed = "<?xml version=\"1.0\"?><!-- a & b --><?pi x & y?><r attr=\"a&b\"><c><![CDATA[x & y]]></c><t>R&D &amp; &#x41; &foo &#12</t></r>";
        let fixed = escape_bare_ampersands(mixed.as_bytes()).expect("bare & 가 있으므로 Some");
        let s = std::str::from_utf8(&fixed).unwrap();
        assert!(s.contains("<!-- a & b -->"), "{s}");
        assert!(s.contains("<?pi x & y?>"), "{s}");
        assert!(s.contains("attr=\"a&b\""), "{s}");
        assert!(s.contains("<![CDATA[x & y]]>"), "{s}");
        assert!(
            s.contains("<t>R&amp;D &amp; &#x41; &amp;foo &amp;#12</t>"),
            "{s}"
        );
        // & 가 없는 문서는 None.
        assert!(escape_bare_ampersands(b"<r><t>plain text</t></r>").is_none());
    }

    #[test]
    fn lsstmd_placeholder_body_is_unavailable_but_named_or_other_target_serial_zero_is_not() {
        // #119: lsStmd 빈 placeholder(serial 0 + 빈 법령명)만 반복 증거 없이 Unavailable,
        // 이름이 있거나 다른 타깃의 serial 0 은 기존 serial 불일치 거부를 유지한다 (INV-10).
        let ls = find_target("lsStmd").unwrap();
        let item = item_119("290519", "001234", "", "20260101");
        let placeholder = |name_tag: &str, serial: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보><법령일련번호>{serial}</법령일련번호><법령ID></법령ID><법령명_한글>{name_tag}</법령명_한글><BasicInfo></BasicInfo></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>  </조문내용></조문단위></조문></법령>"#
            )
        };
        // 양성: serial 0 + 빈 법령명 → Unavailable([lsstmd_placeholder]).
        let verdict = validate_body_xml(placeholder("", "0").as_bytes(), ls, &item, "290519", true);
        assert!(
            matches!(&verdict, XmlVerdict::Unavailable(m) if m.starts_with("[lsstmd_placeholder]") && m.contains("290519")),
            "placeholder 는 Unavailable 이어야 함: {verdict:?}"
        );
        // 음성: 이름이 있는 serial 0 → 기존 serial 불일치 거부(ApiError).
        let named = placeholder("실제법", "0");
        let verdict = validate_body_xml(named.as_bytes(), ls, &item, "290519", true);
        assert!(
            matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body serial mismatch")),
            "이름 있는 serial 0 은 거부해야 함: {verdict:?}"
        );
        // 음성: 다른 serial 불일치(이름 있음).
        let wrong = placeholder("실제법", "12345");
        let verdict = validate_body_xml(wrong.as_bytes(), ls, &item, "290519", true);
        assert!(
            matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body serial mismatch")),
            "serial 불일치는 거부해야 함: {verdict:?}"
        );
        // 음성: 다른 타깃(law)의 serial 0 은 placeholder 예외가 아니다.
        let law = find_target("law").unwrap();
        let law_item = item_119("253527", "001234", "", "20260101");
        let law_zero = r#"<?xml version="1.0" encoding="UTF-8"?><법령><기본정보><법령일련번호>0</법령일련번호><법령명_한글></법령명_한글></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조 목적</조문내용></조문단위></조문></법령>"#;
        let verdict = validate_body_xml(law_zero.as_bytes(), law, &law_item, "253527", true);
        assert!(
            matches!(&verdict, XmlVerdict::ApiError(m) if m.contains("body serial mismatch")),
            "다른 타깃의 serial 0 은 거부해야 함: {verdict:?}"
        );
    }

    #[test]
    fn ordin_body_date_drift_allowed_only_upward_with_full_identity() {
        // #119: ordin 목록 eff 와 본문 시행일자가 다른 드리프트는 본문이 더 새로운
        // 시행일 방향만, 자치법규일련번호·자치법규ID 일치와 함께 좁게 허용한다 (INV-10).
        let ordin = find_target("ordin").unwrap();
        let item = item_119("2200181", "38888", "조례", "20261221");
        let body = |serial: &str, id: &str, date: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><자치법규><자치법규기본정보><자치법규일련번호>{serial}</자치법규일련번호><자치법규ID>{id}</자치법규ID><자치법규명>시험 조례</자치법규명><자치법규종류>조례</자치법규종류><시행일자>{date}</시행일자></자치법규기본정보><조문><조문내용>제1조 목적</조문내용></조문></자치법규>"#
            )
        };
        // 양성: 본문 시행일자(20270101) > eff(20261221), 신원 일치.
        let drift = body("2200181", "38888", "20270101");
        assert_eq!(
            validate_body_xml(drift.as_bytes(), ordin, &item, "2200181", true),
            XmlVerdict::Valid
        );
        // 양성 대조: 정확 일치.
        assert_eq!(
            validate_body_xml(body("2200181", "38888", "20261221").as_bytes(), ordin, &item, "2200181", true),
            XmlVerdict::Valid
        );
        // 음성: 본문 < eff 방향은 거부한다.
        let older = validate_body_xml(body("2200181", "38888", "20260101").as_bytes(), ordin, &item, "2200181", true);
        assert!(
            matches!(&older, XmlVerdict::ApiError(m) if m.contains("body date mismatch")),
            "본문 < eff 는 거부해야 함: {older:?}"
        );
        // 음성: 출처 미확인 캐시(require_xml_date)에는 허용하지 않는다(law 와 동일).
        let cached = validate_body_xml_with_date_policy(drift.as_bytes(), ordin, &item, "2200181", true, true);
        assert!(
            matches!(&cached, XmlVerdict::ApiError(m) if m.contains("body date mismatch")),
            "require_xml_date 에서는 거부해야 함: {cached:?}"
        );
        // 음성: 신원 불일치(자치법규ID).
        let wrong_id = validate_body_xml(body("2200181", "99999", "20270101").as_bytes(), ordin, &item, "2200181", true);
        assert!(matches!(wrong_id, XmlVerdict::ApiError(_)), "신원 불일치 거부: {wrong_id:?}");
        // 음성: 날짜 값 혼입(다른 시행일자).
        let mixed = body("2200181", "38888", "20270101")
            .replace("<시행일자>20270101</시행일자>", "<시행일자>20270101</시행일자><시행일자>20250101</시행일자>");
        let mixed_verdict = validate_body_xml(mixed.as_bytes(), ordin, &item, "2200181", true);
        assert!(
            matches!(&mixed_verdict, XmlVerdict::ApiError(m) if m.contains("body date mismatch")),
            "날짜 혼입은 거부해야 함: {mixed_verdict:?}"
        );
        // 직접 단위 테스트: law_id 가 빈 카탈로그는 신원 근거가 없어 허용하지 않는다.
        let mut fields: HashMap<String, Vec<String>> = HashMap::new();
        fields.insert("자치법규일련번호".to_string(), vec!["2200181".to_string()]);
        fields.insert("자치법규ID".to_string(), vec!["38888".to_string()]);
        let vals = vec!["20270101".to_string()];
        assert!(ordin_body_date_drift_allowed(ordin, &fields, &item, "2200181", "20261221", "20270101", &vals));
        let no_law_id = item_119("2200181", "", "조례", "20261221");
        assert!(!ordin_body_date_drift_allowed(ordin, &fields, &no_law_id, "2200181", "20261221", "20270101", &vals));
        assert!(!ordin_body_date_drift_allowed(ordin, &fields, &item, "2200181", "20261221", "20260101", &vals));
        assert!(!ordin_body_date_drift_allowed(ordin, &fields, &item, "2200181", "20261221", "20261221", &vals));
    }
}
