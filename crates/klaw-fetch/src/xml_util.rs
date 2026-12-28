use crate::targets::{SerialSpec, TargetSpec};
use anyhow::{anyhow, Result};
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
                if got != want_kind {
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
}
