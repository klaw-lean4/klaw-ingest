//! Shared 국세법령정보시스템 (taxlaw.nts.go.kr) scraper, XML builders, and helpers.
//!
//! Used by both `klaw-fetch` (`--include-nts` for `prec`, `ntsCgmExpc`, `moefCgmExpc`)
//! and the standalone `klaw-fetch-nts` CLI.

use crate::rate::RateLimiter;
use anyhow::{anyhow, Result};
use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use reqwest::redirect::Policy;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
pub const DEFAULT_ACTION_URL: &str = "https://taxlaw.nts.go.kr/action.do";
pub const DEFAULT_LAW_PREC_URL: &str = "https://www.law.go.kr/LSW/precInfoP.do";
pub const ACTION_ID: &str = "ASIQTB002PR01";
#[allow(dead_code)]
pub const SOURCE_NTS: &str = "국세법령정보시스템";
pub const RETRY_BACKOFF_SECS: [u64; 2] = [2, 5];

pub const STATUS_OK: &str = "OK";
pub const STATUS_EMPTY: &str = "EMPTY_CONTENT";
pub const STATUS_NO_DCM_ID: &str = "NO_DCM_ID";
pub const STATUS_API_FAIL: &str = "API_FAIL";
pub const STATUS_IDENTITY_MISMATCH: &str = "IDENTITY_MISMATCH";

#[derive(Debug, Clone)]
pub struct NtsEndpointConfig {
    pub action_url: String,
    pub law_prec_url: String,
}

impl Default for NtsEndpointConfig {
    fn default() -> Self {
        Self {
            action_url: DEFAULT_ACTION_URL.to_string(),
            law_prec_url: DEFAULT_LAW_PREC_URL.to_string(),
        }
    }
}

/// NTS 엔드포인트 URL 경계 검사 (`klaw-fetch`·`klaw-fetch-nts` 공용, #14, #61).
/// 쿼리·조각·자격 증명이 붙은 주소는 요청 조립을 깨거나 민감 정보를 노출하므로 거부하고,
/// 평문 `http://` 는 루프백(`localhost`, `127.0.0.0/8`, `::1`) 시험 서버에만 허용한다.
/// 파싱 실패 오류 메시지에도 원문 URL을 싣지 않아 userinfo(비밀번호 등)가 평문으로 노출되지 않게 한다.
pub fn validate_nts_endpoint_url(flag: &str, raw: &str) -> Result<String> {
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

#[derive(Debug, Clone, Default)]
pub struct EvtInfo {
    pub kind_name: String,
    pub kind_code: String,
}

#[derive(Debug, Clone)]
pub struct PrecRecord {
    pub serial: String,
    pub status: String,
    pub msg: String,
    #[allow(dead_code)]
    pub ntst_dcm_id: String,
    pub title: String,
    pub case_no: String,
    pub date: String,
    pub court: String,
    pub r#type: String,
    pub evt_kind: String,
    pub evt_kind_code: String,
    pub gist: String,
    pub refs: String,
    pub ref_precs: String,
    pub content: String,
    pub xml: String,
}

#[derive(Debug, Clone, Default)]
pub struct CgmMeta {
    pub org_code: String,
    pub org_name: String,
    pub inq_code: String,
    pub inq_name: String,
    pub name: String,
    pub kind: String,
    pub eff: String,
    pub data_date: String,
}

#[derive(Debug, Clone)]
pub struct CgmExpcRecord {
    pub serial: String,
    pub status: String,
    pub msg: String,
    #[allow(dead_code)]
    pub ntst_dcm_id: String,
    pub title: String,
    pub doc_no: String,
    pub date: String,
    pub org_code: String,
    pub org_name: String,
    pub inq_code: String,
    pub inq_name: String,
    pub reg_dt: String,
    pub gist: String,
    pub reply: String,
    pub reason: String,
    pub refs: String,
    pub data_date: String,
    pub xml: String,
}

pub fn dcs_label(code: &str) -> &'static str {
    match code {
        "01" => "각하",
        "02" => "채택",
        "03" => "불채택",
        "04" => "일부채택",
        "05" => "기각",
        "06" => "경정",
        "07" => "인용",
        "08" => "일부인용",
        "09" => "재조사",
        "10" => "국승",
        "11" => "국패",
        "12" => "일부국패",
        "13" => "일부국승",
        "14" => "합헌",
        "15" => "위헌",
        "16" => "헌법불합치",
        "19" => "수범",
        "20" => "지적",
        "22" => "유죄",
        "23" => "일부유죄",
        "24" => "무죄",
        "99" => "기타",
        "ZZ" => "",
        _ => "판결",
    }
}

pub fn cl_cd_label(code: &str) -> Option<&'static str> {
    Some(match code {
        "01" => "사전답변",
        "02" => "질의회신",
        "03" => "과세기준자문",
        "04" => "고시서면질의",
        "05" => "과세적부",
        "06" => "이의신청",
        "07" => "심사청구",
        "08" => "심판청구",
        "09" => "판례",
        "10" => "헌재",
        "11" => "감사",
        "12" => "부실",
        "13" => "쟁점",
        "14" => "납세자보호위원회심의사례",
        "20" => "주요대법원판결",
        "21" => "주요세법해석사례",
        "31" => "해석정비",
        "32" => "해석유보",
        "41" => "법제처해석례",
        _ => return None,
    })
}

pub fn clean_xml_text(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            let n = c as u32;
            !(n <= 0x08 || n == 0x0b || n == 0x0c || (0x0e..=0x1f).contains(&n))
        })
        .collect()
}

pub fn cdata(s: &str) -> String {
    clean_xml_text(s).replace("]]>", "]]]]><![CDATA[>")
}

pub fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in clean_xml_text(s).chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(c),
        }
    }
    out
}

fn valid_calendar_date(y: u32, m: u32, d: u32) -> bool {
    if y == 0 || !(1..=12).contains(&m) || d == 0 {
        return false;
    }
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let days = match m {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    d <= days
}

fn format_valid_date(y: u32, m: u32, d: u32) -> String {
    if valid_calendar_date(y, m, d) {
        format!("{y:04}{m:02}{d:02}")
    } else {
        String::new()
    }
}

/// Normalize a source date to `YYYYMMDD`, or return an empty string when the
/// value is not a real calendar date. Invalid or non-date source values must
/// not be copied into a date field or salvaged by taking arbitrary digits:
/// a bogus date silently corrupts downstream date comparisons, while an
/// empty field is the existing representation of a missing date.
pub fn normalize_yyyymmdd(raw: &str) -> String {
    let raw = raw.trim();
    // Compact `YYYYMMDD` / `YYYYMMDDHHMMSS` only; any other digit string is
    // not a date merely because its first eight digits look like one.
    if raw.bytes().all(|b| b.is_ascii_digit()) && (raw.len() == 8 || raw.len() == 14) {
        if raw.len() == 14 {
            let (hh, mm, ss) = (
                raw[8..10].parse::<u32>().unwrap_or(99),
                raw[10..12].parse::<u32>().unwrap_or(99),
                raw[12..14].parse::<u32>().unwrap_or(99),
            );
            if hh >= 24 || mm >= 60 || ss >= 60 {
                return String::new();
            }
        }
        return format_valid_date(
            raw[0..4].parse().unwrap_or(0),
            raw[4..6].parse().unwrap_or(0),
            raw[6..8].parse().unwrap_or(0),
        );
    }
    static SEP_DATE: OnceLock<Regex> = OnceLock::new();
    let sep = SEP_DATE.get_or_init(|| {
        // Separated dates may carry the Korean trailing period after the day
        // (`2025.01.19.`, `2024. 2. 29.`); `klaw-xml` `kdocs::doc_date`
        // normalizes the same shape, and an ntsCgmExpc catalog `해석일자`
        // such as `2024.3.5.` reaches the `meta.eff` date fallback verbatim.
        // At most one trailing period, and compact digit strings stay exact.
        Regex::new(
            r"^(\d{4})[.\-/년]\s*(\d{1,2})[.\-/월]\s*(\d{1,2})일?\.?(?:[ T](\d{1,2}):(\d{2})(?::(\d{2}))?)?$",
        )
        .unwrap()
    });
    if let Some(c) = sep.captures(raw) {
        if let Some(hh) = c.get(4) {
            let hh: u32 = hh.as_str().parse().unwrap_or(99);
            let mm: u32 = c[5].parse().unwrap_or(99);
            let ss: u32 = c.get(6).map_or(0, |v| v.as_str().parse().unwrap_or(99));
            if hh >= 24 || mm >= 60 || ss >= 60 {
                return String::new();
            }
        }
        return format_valid_date(
            c[1].parse().unwrap_or(0),
            c[2].parse().unwrap_or(0),
            c[3].parse().unwrap_or(0),
        );
    }
    String::new()
}

fn unescape_html_entities(s: &str) -> String {
    static NAMED: OnceLock<Regex> = OnceLock::new();
    static AMP: OnceLock<Regex> = OnceLock::new();
    static NUM_DEC: OnceLock<Regex> = OnceLock::new();
    static NUM_HEX: OnceLock<Regex> = OnceLock::new();
    // 이름 엔티티는 대소문자를 가리지 않는다 (`&AMP;`·`&LT;` 포함, #14).
    // `&amp;` 는 마지막에 풀어 `&amp;lt;` 가 `<` 로 이중 해제되지 않게 한다.
    let named = NAMED.get_or_init(|| {
        Regex::new(r"(?i)&(nbsp|lt|gt|quot|apos|middot);").unwrap()
    });
    let mut out = named
        .replace_all(s, |caps: &regex::Captures| {
            match caps[1].to_ascii_lowercase().as_str() {
                "nbsp" => "\u{00a0}",
                "lt" => "<",
                "gt" => ">",
                "quot" => "\"",
                "apos" => "'",
                _ => "·",
            }
            .to_string()
        })
        .into_owned()
        .replace("&#39;", "'");
    let dec = NUM_DEC.get_or_init(|| Regex::new(r"&#(\d+);").unwrap());
    out = dec
        .replace_all(&out, |caps: &regex::Captures| {
            caps[1]
                .parse::<u32>()
                .ok()
                .and_then(char::from_u32)
                // 숫자 참조 탭(&#9;)은 셀 경계 탭으로 둔갑하지 않게 공백으로 접는다.
                .map(|c| if c == '\t' { " ".to_string() } else { c.to_string() })
                .unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned();
    let hex = NUM_HEX.get_or_init(|| Regex::new(r"(?i)&#x([0-9a-f]+);").unwrap());
    out = hex
        .replace_all(&out, |caps: &regex::Captures| {
            u32::from_str_radix(&caps[1], 16)
                .ok()
                .and_then(char::from_u32)
                .map(|c| if c == '\t' { " ".to_string() } else { c.to_string() })
                .unwrap_or_else(|| caps[0].to_string())
        })
        .into_owned();
    let amp = AMP.get_or_init(|| Regex::new(r"(?i)&amp;").unwrap());
    amp.replace_all(&out, "&").into_owned()
}

/// `inner`(태그 이름 시작~`>` 직전)가 `</script`·`</style` 닫힘 태그인지 판정한다.
/// 이름은 정확한 경계(끝·공백·`/`)까지만 인정해 `</style>`(이름 5바이트) 같은 짧은 이름을
/// 놓치거나 `</stylesheet>` 를 오인하지 않는다.
fn is_script_style_close_tag(inner: &[u8]) -> bool {
    let Some(rest) = inner.strip_prefix(b"/") else {
        return false;
    };
    [b"script".as_slice(), b"style".as_slice()]
        .into_iter()
        .any(|name| {
            rest.len() >= name.len()
                && rest[..name.len()].eq_ignore_ascii_case(name)
                && rest
                    .get(name.len())
                    .is_none_or(|&b| b.is_ascii_whitespace() || b == b'/')
        })
}

/// `seg` 가 공백으로만 구분된 하나 이상의 닫힌 태그 리터럴(`<name...>`, `</name...>`, `<!...>`)만으로
/// 이루어져 있고 태그 밖에 일반 텍스트가 전혀 없으면 `true`.
/// `</script`·`</style` 닫힘 리터럴은 단일 태그여도 인정하지 않는다: `script`/`style`
/// 시작 태그의 인용값 안에 있으면 `tag_end` 가 `open_end` 를 그 리터럴 너머로 밀어
/// `strip_script_style` 이 실제 닫힘을 놓치고 뒤쪽 본문을 문서 끝까지 버린다(BLK-1).
fn is_closed_tag_literals_only(seg: &[u8]) -> bool {
    let mut k = 0usize;
    let mut count = 0usize;
    while k < seg.len() {
        while seg.get(k).is_some_and(|b| b.is_ascii_whitespace()) {
            k += 1;
        }
        if k == seg.len() {
            break;
        }
        if seg.get(k) != Some(&b'<')
            || !seg
                .get(k + 1)
                .is_some_and(|n| n.is_ascii_alphabetic() || *n == b'/' || *n == b'!')
        {
            return false;
        }
        let body = &seg[k + 1..];
        let Some(rel_gt) = body.iter().position(|&c| c == b'>') else {
            return false;
        };
        let inner = &body[..rel_gt];
        if inner.contains(&b'<') {
            return false;
        }
        if is_script_style_close_tag(inner) {
            return false;
        }
        k += 1 + rel_gt + 1;
        count += 1;
    }
    count > 0
}

/// 인용 속성값(`outer_q` 로 감싼 구간) 안의 `at`(`<`)에서 시작하는 중첩 HTML 요소 태그
/// (`<b ...>`, `</b>`, `<br/>` 등; `script`·`style` 제외)를 파싱해
/// `(닫는_gt_위치, 태그_이름, 닫는_태그_여부, 자기닫힘_여부)` 를 돌려준다.
/// `>` 보다 먼저 바깥 인용 부호(`outer_q`)나 중첩 `<` 를 만나면 `None` 이다.
fn parse_inner_elem_tag(
    bytes: &[u8],
    at: usize,
    outer_q: u8,
) -> Option<(usize, &[u8], bool, bool)> {
    let mut j = at + 1;
    let closing = bytes.get(j) == Some(&b'/');
    if closing {
        j += 1;
    }
    if !bytes.get(j).is_some_and(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let name_start = j;
    while bytes
        .get(j)
        .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
    {
        j += 1;
    }
    let name = &bytes[name_start..j];
    if name.eq_ignore_ascii_case(b"script") || name.eq_ignore_ascii_case(b"style") {
        return None;
    }
    let &next = bytes.get(j)?;
    if !next.is_ascii_whitespace() && next != b'/' && next != b'>' {
        return None;
    }
    if closing {
        while bytes.get(j).is_some_and(|b| b.is_ascii_whitespace()) {
            j += 1;
        }
        return (bytes.get(j) == Some(&b'>')).then_some((j, name, true, false));
    }
    let inner_q = if outer_q == b'"' { b'\'' } else { b'"' };
    let mut in_inner_q = false;
    while let Some(&c) = bytes.get(j) {
        if c == outer_q {
            return None;
        }
        if in_inner_q {
            if c == inner_q {
                in_inner_q = false;
            }
        } else if c == inner_q {
            in_inner_q = true;
        } else if c == b'<' {
            return None;
        } else if c == b'>' {
            let self_closing = bytes[j - 1] == b'/'
                && (j - 1 == name_start + name.len()
                    || bytes[j - 2].is_ascii_whitespace()
                    || bytes[j - 2] == inner_q);
            return Some((j, name, false, self_closing));
        }
        j += 1;
    }
    None
}

/// HTML5 속성 이름에 쓸 수 있는 바이트: 공백·제어 문자·`"`·`'`·`<`·`>`·`/`·`=` 를 뺀 모든 바이트.
/// 태그 구분자·인용 부호·`<` 는 속성 이름이 아니므로 닫히지 않은 인용의 폴백 신호로 남는다.
fn is_html5_attr_name_byte(b: u8) -> bool {
    !b.is_ascii_whitespace()
        && !b.is_ascii_control()
        && !matches!(b, b'"' | b'\'' | b'<' | b'>' | b'/' | b'=')
}

/// `at` 의 `<` 에서 시작하는 태그의 닫는 `>` 위치. 속성 이름·`=`·인용
/// 속성값을 상태로 구분하므로 인용값 안의 `>` 는 태그 끝이 아니고,
/// 인용 없는 값 안의 `="` 나 아포스트로피(`title=don't`)는 인용 시작으로
/// 보지 않는다.
///
/// 닫히지 않은 인용이 뒤쪽 본문·태그의 인용과 짝지어 본문을 삼키지 않도록:
/// - 속성 이름은 ASCII 식별자(`[A-Za-z_:][A-Za-z0-9_.:-]*`)를 허용하고, 그 밖의
///   HTML5 속성명(`1x`·`한글`·`-x`·`.x`·`@x` 등)은 `=` 가 뒤따를 때만 인정한다.
///   HTML5 파싱 오류인 빈 속성명(`="a"`·`='a'`·`=a`)도 `=` 가 뒤따르는 값 있는
///   속성으로 인정해 base 와 같은 태그 끝을 찾는다(nb-4).
///   닫는 인용 뒤 한글 본문·고립 인용 부호(`" 정의 ">`)·태그 밖 `<`·비식별 무값
///   속성 조각(`" 1>`)이 오면 `None` 으로 폴백한다.
/// - 인용값 앞부분의 균형 잡힌 중첩 요소(`<b>...</b>`, `<a href='/x'>...</a>`)는
///   내부 마크업 리터럴로 건너뛰되, 짝 없는 `>` 뒤에 일반 텍스트와 태그·속성 조각
///   (`<b>x" class=...`, `<b> a=b`, `a<b and c=d`)이 섞이면 닫히지 않은 인용과
///   구문상 동형이므로 본문 보존을 우선해 첫 `>` 로 폴백한다. 반면 `>` 뒤 태그
///   리터럴이 `>` 로 끝나는 꼬리(`a > <b> <i>`), 첫 `>` 와 태그 사이에 공백만 있는
///   꼬리(`a > <b>제1조`), 닫는 인용 바로 뒤 `>` 로 태그가 끝나는 꼬리는 정상
///   인용값으로 인정한다. `</script`·`</style` 닫힘 리터럴은 단일 태그여도
///   인정하지 않아 script/style 시작 태그가 닫힘을 삼키지 않는다(BLK-1).
/// - 비인용 속성값의 처음·중간·연속 `<?...?>`·`<!--...-->` 리터럴은 값으로 삼켜
///   `>` 누출을 막고, 일반 `<` 뒤 첫 `>` 에서는 태그를 끝낸다. 값 시작의 리터럴은
///   뒤에 태그가 섞여도(`<?a> <b?>`) 소비하고, 값 중간 리터럴은 내부 `>` 뒤에 새 `<` 가
///   있을 때만 소비하지 않는다.
/// - 다만 `<a title="unclosed>제1조 ">` 나 `<a title="abc>제1조 " class="x">` 처럼
///   짝 없는 `>` 뒤에 태그 없이 공백·`/`·`>` 또는 유효 ASCII 속성만 동반하는 인용구는
///   정상 태그 `<a title="a > b ">`·`<a title="a > b " class="x">` 와 토큰열이 완전히
///   같아 구문만으로 구분할 수 없다.
fn tag_end(bytes: &[u8], at: usize) -> Option<usize> {
    let mut i = at + 1;
    let closing = bytes.get(i) == Some(&b'/');
    if closing {
        i += 1;
    }
    // 태그 이름.
    let name_start = i;
    while bytes
        .get(i)
        .is_some_and(|b| !b.is_ascii_whitespace() && *b != b'/' && *b != b'>')
    {
        i += 1;
    }
    let is_script_or_style = !closing
        && (bytes[name_start..i].eq_ignore_ascii_case(b"script")
            || bytes[name_start..i].eq_ignore_ascii_case(b"style"));
    loop {
        while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
            i += 1;
        }
        match bytes.get(i) {
            None => return None,
            Some(b'>') => return Some(i),
            Some(b'/') => {
                i += 1;
                continue;
            }
            // 태그 밖 `<` 나 속성 이름 자리의 인용 부호는 닫히지 않은 인용이
            // 본문을 삼킨 신호다.
            Some(&b) if b.is_ascii_alphabetic() || matches!(b, b'_' | b':') => {
                // 속성 이름: ASCII 식별자(`[A-Za-z_:][A-Za-z0-9_.:-]*`).
                i += 1;
                while bytes.get(i).is_some_and(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'.' | b'-')
                }) {
                    i += 1;
                }
            }
            // HTML5 유효 속성명(`1x`·`한글`·`-x`·`.x`·`@x` 등 ASCII 식별자 밖의 시작)은
            // `=` 가 뒤따르는 값 있는 속성일 때만 인정한다. 값 없는 비식별 속성명은
            // 닫히지 않은 인용 뒤 본문 조각(`" 1>`)과 구분할 수 없어 계속 거부한다.
            Some(&b) if is_html5_attr_name_byte(b) => {
                i += 1;
                while bytes.get(i).is_some_and(|&b| is_html5_attr_name_byte(b)) {
                    i += 1;
                }
                let mut eq = i;
                while bytes.get(eq).is_some_and(|b| b.is_ascii_whitespace()) {
                    eq += 1;
                }
                if bytes.get(eq) != Some(&b'=') {
                    return None;
                }
                i = eq;
            }
            // HTML5 파싱 오류인 빈 속성명(`="a"`·`='a'`·`=a`)은 base 와 같이
            // `=` 뒤 값을 속성값으로 인정한다. 여기서 거부하면 `tag_end` 가 첫 `>`
            // (인용값 안의 `>`)로 폴백해 `c">제1조` 같은 잔여 조각이 본문에 남는다(nb-4).
            Some(&b'=') => {}
            _ => return None,
        }
        while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            continue; // 값 없는 속성.
        }
        i += 1;
        while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace()) {
            i += 1;
        }
        match bytes.get(i) {
            Some(&q @ (b'"' | b'\'')) => {
                i += 1;
                let mut any_gt: Option<usize> = None;
                let mut first_lt_after_any_gt: Option<usize> = None;
                let mut unmatched_gt: Option<usize> = None;
                let mut lt_after_unmatched_gt: Option<usize> = None;
                let mut skipped_quote_after_gt = false;
                let mut elem_stack: Vec<&[u8]> = Vec::new();
                let mut balance_ok = true;
                loop {
                    let &b = bytes.get(i)?;
                    if b == q {
                        // 닫는 인용 뒤는 공백·`/`·`>`·문서 끝이어야 한다.
                        // 아니면 본문 속 인용 부호로 보고 계속 찾는다.
                        let after_ok = bytes
                            .get(i + 1)
                            .is_none_or(|n| n.is_ascii_whitespace() || *n == b'/' || *n == b'>');
                        if after_ok {
                            // `>` 를 지난 뒤 본문 인용 부호를 건너뛴 적이
                            // 있으면 이 후보는 본문 인용의 짝일 수 있어
                            // 닫는 인용으로 인정하지 않고 폴백한다.
                            if skipped_quote_after_gt {
                                return None;
                            }
                            let (eff_gt, eff_lt) =
                                if balance_ok && elem_stack.is_empty() && !is_script_or_style {
                                    (unmatched_gt, lt_after_unmatched_gt)
                                } else {
                                    (any_gt, first_lt_after_any_gt)
                                };
                            if let (Some(gt), Some(lt)) = (eff_gt, eff_lt) {
                                let between = &bytes[gt + 1..lt];
                                let seg = bytes[lt..i].trim_ascii_end();
                                // `>` 뒤 `<tag>...` 꼬리는 태그 리터럴이 `>` 로 끝나거나,
                                // 첫 `>` 와 태그 사이에 공백만 있거나, 닫는 인용 바로 뒤 `>` 로
                                // 태그가 끝나는 정상 인용값이면 인정한다. 그 밖의 꼬리
                                // (`<b>x" class=...`)는 닫히지 않은 인용과 구분할 수 없어 폴백한다.
                                let single_bare_tag = !seg[1..].contains(&b'<')
                                    && !seg.contains(&b'=')
                                    && (seg.ends_with(b">")
                                        || between.iter().all(|c| c.is_ascii_whitespace())
                                        || bytes.get(i + 1) == Some(&b'>'));
                                let closed_literals_only =
                                    between.iter().all(|c| c.is_ascii_whitespace())
                                        && is_closed_tag_literals_only(seg);
                                if is_script_or_style {
                                    // script/style 시작 태그는 base 와 같은 조건(`seg` 에 `<`·`=`
                                    // 없음)만 인정한다: 인용값 안의 태그 리터럴 꼬리 때문에
                                    // `open_end` 가 닫힘 탐색 시작을 넘어가면 `strip_script_style`
                                    // 이 실제 닫힘을 놓치고 뒤쪽 본문을 버린다(BLK-1).
                                    if seg[1..].contains(&b'<') || seg.contains(&b'=') {
                                        return None;
                                    }
                                } else if !single_bare_tag && !closed_literals_only {
                                    return None;
                                }
                            }
                            i += 1;
                            break;
                        } else if any_gt.is_some() {
                            skipped_quote_after_gt = true;
                        }
                    } else if b == b'>' {
                        if any_gt.is_none() {
                            any_gt = Some(i);
                        }
                        if balance_ok && elem_stack.is_empty() && unmatched_gt.is_none() {
                            unmatched_gt = Some(i);
                        }
                    } else if b == b'<' {
                        let is_tag_like = bytes
                            .get(i + 1)
                            .is_some_and(|n| n.is_ascii_alphabetic() || *n == b'/' || *n == b'!');
                        if any_gt.is_some() && first_lt_after_any_gt.is_none() && is_tag_like {
                            first_lt_after_any_gt = Some(i);
                        }
                        if unmatched_gt.is_some() {
                            if lt_after_unmatched_gt.is_none() && is_tag_like {
                                lt_after_unmatched_gt = Some(i);
                            }
                        } else if balance_ok {
                            if let Some((tag_gt, name, closing, self_closing)) =
                                parse_inner_elem_tag(bytes, i, q)
                            {
                                if any_gt.is_none() {
                                    any_gt = bytes[i..=tag_gt]
                                        .iter()
                                        .position(|&c| c == b'>')
                                        .map(|rel| i + rel);
                                }
                                if closing {
                                    if elem_stack
                                        .pop()
                                        .is_none_or(|open| !open.eq_ignore_ascii_case(name))
                                    {
                                        balance_ok = false;
                                    }
                                } else if !self_closing {
                                    if elem_stack.len() >= 16 {
                                        balance_ok = false;
                                    } else {
                                        elem_stack.push(name);
                                    }
                                }
                                i = tag_gt + 1;
                                continue;
                            } else if is_tag_like {
                                balance_ok = false;
                            }
                        }
                    }
                    i += 1;
                }
            }
            _ => {
                // 인용 없는 값: 공백·`>` 전까지가 값이고 인용 부호는 리터럴이다.
                // 처음·중간·연속 `<?...?>`·`<!--...-->` 리터럴은 값으로 삼켜 닫는 `>` 누출을
                // 막고, 일반 `<` 뒤 첫 `>` 에서는 태그를 끝낸다. 값 시작의 리터럴은
                // 뒤에 본문 태그가 섞여도(`<?a> <b?>`) base 처럼 소비하고, 값 중간의
                // 리터럴은 내부 `>` 뒤에 새 `<` 가 있으면 본문을 지키려 소비하지 않는다.
                let value_start = i;
                while let Some(&b) = bytes.get(i) {
                    if b.is_ascii_whitespace() || b == b'>' {
                        break;
                    }
                    let rest = &bytes[i..];
                    let literal_len = [(b"<?".as_slice(), b"?>".as_slice()), (b"<!--", b"-->")]
                        .into_iter()
                        .find_map(|(open, close)| {
                            let tail = rest.strip_prefix(open)?;
                            let rel = tail.windows(close.len()).position(|w| w == close)?;
                            let inner = &tail[..rel];
                            let crosses_tag = inner
                                .iter()
                                .position(|&c| c == b'>')
                                .is_some_and(|gt| inner[gt + 1..].contains(&b'<'));
                            (i == value_start || !crosses_tag)
                                .then_some(open.len() + rel + close.len())
                        });
                    if let Some(step) = literal_len {
                        i += step;
                    } else {
                        i += 1;
                    }
                }
            }
        }
    }
}

/// 인용 인식 태그 끝. 인용이 닫히지 않은 태그는 첫 `>` 에서 끝난 것으로 본다.
fn tag_end_or_first_gt(lower: &str, at: usize) -> Option<usize> {
    tag_end(lower.as_bytes(), at)
        .or_else(|| lower[at..].find('>').map(|rel| at + rel))
}

/// 주석·PI·`<script>`·`<style>` 을 좌→우 단일 패스로 제거한다 (#14).
/// 주석 안의 `<script>` 토큰과 script 안의 `<!--` 토큰이 서로를 삼키지 않도록
/// 먼저 만난 구간을 통째로 건너뛴다. 일반 태그는 속성 인용을 인식해 통째로
/// 복사하므로 속성값 안의 `<!--`·`<?`·`<script>` 리터럴이 구간 시작으로
/// 오인되지 않는다. script/style 닫힘이 없으면 문서 끝까지가 본문이고,
/// 짝이 틀린 닫힘(`</style>`, `</scriptx>`, `</script.foo>`)은 본문을
/// 끝내지 않는다.
fn strip_script_style(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    // 태그 이름 경계: 이름 뒤는 공백·`/`·`>`·문서 끝만 허용한다.
    let name_boundary = |after: usize| {
        bytes
            .get(after)
            .is_none_or(|b| b.is_ascii_whitespace() || *b == b'/' || *b == b'>')
    };
    let mut out = String::with_capacity(html.len());
    let mut pos = 0usize;
    while pos < html.len() {
        let Some(rel) = lower[pos..].find('<') else {
            out.push_str(&html[pos..]);
            break;
        };
        let at = pos + rel;
        out.push_str(&html[pos..at]);
        let rest = &lower[at..];
        if rest.starts_with("<!--") {
            out.push(' ');
            let Some(rel) = lower[at + 4..].find("-->") else {
                return out;
            };
            pos = at + 4 + rel + 3;
        } else if rest.starts_with("<?") {
            out.push(' ');
            let Some(rel) = lower[at + 2..].find("?>") else {
                return out;
            };
            pos = at + 2 + rel + 2;
        } else if let Some(name) = ["script", "style"].into_iter().find(|name| {
            rest.starts_with(&format!("<{name}")) && name_boundary(at + 1 + name.len())
        }) {
            out.push(' ');
            let Some(open_end) = tag_end_or_first_gt(&lower, at) else {
                return out;
            };
            let close_needle = format!("</{name}");
            let mut search_from = open_end + 1;
            let close_at = loop {
                let Some(close_rel) = lower[search_from..].find(&close_needle) else {
                    return out;
                };
                let cand = search_from + close_rel;
                if !name_boundary(cand + close_needle.len()) {
                    search_from = cand + close_needle.len();
                    continue;
                }
                break cand;
            };
            let Some(close_end) = tag_end_or_first_gt(&lower, close_at) else {
                return out;
            };
            pos = close_end + 1;
        } else if bytes
            .get(at + 1)
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'!' || *b == b'/')
        {
            // 일반 태그는 인용 인식으로 통째 복사해 뒤 단계(br·셀·태그
            // 제거)가 처리하게 한다. 닫는 `>` 가 없으면 나머지를 그대로 둔다.
            match tag_end_or_first_gt(&lower, at) {
                Some(end) => {
                    out.push_str(&html[at..=end]);
                    pos = end + 1;
                }
                None => {
                    out.push_str(&html[at..]);
                    break;
                }
            }
        } else {
            // 태그가 아닌 `<` (예: `<주문>`, `a < b`)는 그대로 둔다.
            out.push('<');
            pos = at + 1;
        }
    }
    out
}

/// 남은 태그를 인용 인식으로 걷어낸다 (#14). 속성이 붙은 `<br class=...>` 는
/// 줄바꿈, 표 셀 닫힘(`</td>`·`</th>`)은 탭 경계, 블록 닫힘은 줄바꿈,
/// 그 밖의 태그는 공백이 된다. 속성값 안의 `>` 에서 태그가 끝나지 않으므로
/// `title="<!-- x -->"` 같은 값의 조각이 텍스트로 남지 않는다. ASCII
/// 영문자·`!` 로 시작하는 태그만 제거하고 `<주문>` 같은 한글 꺾쇠 표기는
/// 보존한다.
fn strip_tags(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut pos = 0usize;
    while pos < s.len() {
        let Some(rel) = lower[pos..].find('<') else {
            out.push_str(&s[pos..]);
            break;
        };
        let at = pos + rel;
        out.push_str(&s[pos..at]);
        let mut i = at + 1;
        let closing = bytes.get(i) == Some(&b'/');
        if closing {
            i += 1;
        }
        let name_start = i;
        if bytes
            .get(i)
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'!')
        {
            i += 1;
            while bytes.get(i).is_some_and(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-')
            }) {
                i += 1;
            }
        }
        let name = &lower[name_start..i];
        // 이름이 비면(`< b >`, `<>`) 태그가 아닌 일반 텍스트다.
        // 이름 뒤 경계(공백·`/`·`>`)가 없어도 태그가 아니다.
        let boundary = !name.is_empty()
            && bytes
            .get(i)
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'/' || *b == b'>');
        let Some(end) = boundary.then(|| tag_end_or_first_gt(&lower, at)).flatten() else {
            out.push('<');
            pos = at + 1;
            continue;
        };
        // 셀·블록 닫힘은 이름 뒤가 공백뿐일 때만 경계로 친다.
        let bare_close = closing && bytes[i..end].iter().all(|b| b.is_ascii_whitespace());
        let is_heading =
            name.len() == 2 && name.starts_with('h') && name.as_bytes()[1].is_ascii_digit();
        if !closing && name == "br" {
            out.push('\n');
        } else if bare_close && (name == "td" || name == "th") {
            out.push('\t');
        } else if bare_close
            && (matches!(name, "p" | "div" | "tr" | "li") || is_heading)
        {
            out.push('\n');
        } else {
            out.push(' ');
        }
        pos = end + 1;
    }
    out
}

pub fn html_to_text(html: &str) -> String {
    static RX_WS: OnceLock<Regex> = OnceLock::new();
    let rx_ws = RX_WS.get_or_init(|| Regex::new(r"[ \u{00a0}]+").unwrap());

    // 주석·PI·script/style 은 단일 패스로 걷어 서로의 토큰을 삼키지 않게 한다.
    let s = strip_script_style(html);
    // 원본 탭은 셀 경계와 섞이지 않게 공백으로 접는다.
    let s = s.replace('\t', " ");
    // br·셀·블록 경계를 남기며 태그를 인용 인식으로 걷어낸다.
    let s = strip_tags(&s);
    let s = unescape_html_entities(&s);
    s.split('\n')
        .map(|ln| {
            let mut line = rx_ws
                .replace_all(ln, " ")
                .split('\t')
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("\t");
            // 마지막 셀의 닫힘 태그가 남긴 탭 하나만 걷는다. 마지막 셀이
            // 비어 있으면 탭이 하나 더 남아 빈 열이 보존된다.
            if line.ends_with('\t') {
                line.pop();
            }
            line
        })
        .filter(|ln| !ln.trim_matches(['\t', ' ']).is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn build_prec_xml(rec: &PrecRecord) -> String {
    let mut parts = String::from(r#"<?xml version="1.0" encoding="UTF-8"?><PrecService>"#);
    let push_tag = |out: &mut String, name: &str, val: &str, is_cdata: bool| {
        if is_cdata {
            out.push_str(&format!("<{name}><![CDATA[{}]]></{name}>", cdata(val)));
        } else {
            out.push_str(&format!("<{name}>{}</{name}>", xml_escape(val)));
        }
    };
    push_tag(&mut parts, "판례정보일련번호", &rec.serial, false);
    push_tag(&mut parts, "사건명", &rec.title, true);
    push_tag(&mut parts, "사건번호", &rec.case_no, false);
    push_tag(&mut parts, "선고일자", &rec.date, false);
    push_tag(&mut parts, "선고", "선고", false);
    push_tag(&mut parts, "법원명", &rec.court, false);
    // 법원을 모르면 종류코드를 지어내지 않는다 (#14): 대법원만 400201,
    // 이름에 "법원"이 있는 하급심만 400202, 그 외(빈 값·헌법재판소 등)는 빈 코드.
    let court_code = if rec.court == "대법원" {
        "400201"
    } else if rec.court.contains("법원") {
        "400202"
    } else {
        ""
    };
    push_tag(&mut parts, "법원종류코드", court_code, false);
    push_tag(&mut parts, "사건종류명", &rec.evt_kind, true);
    push_tag(&mut parts, "사건종류코드", &rec.evt_kind_code, false);
    push_tag(&mut parts, "판결유형", &rec.r#type, false);
    push_tag(&mut parts, "판시사항", &rec.gist, true);
    push_tag(&mut parts, "판결요지", &rec.gist, true);
    push_tag(&mut parts, "참조조문", &rec.refs, true);
    push_tag(&mut parts, "참조판례", &rec.ref_precs, true);
    push_tag(&mut parts, "판례내용", &rec.content, true);
    parts.push_str("</PrecService>");
    parts
}

pub fn build_cgm_expc_xml(rec: &CgmExpcRecord) -> String {
    let mut parts = String::from(r#"<?xml version="1.0" encoding="UTF-8"?><CgmExpcService>"#);
    let push_tag = |out: &mut String, name: &str, val: &str, is_cdata: bool| {
        if is_cdata {
            out.push_str(&format!("<{name}><![CDATA[{}]]></{name}>", cdata(val)));
        } else {
            out.push_str(&format!("<{name}>{}</{name}>", xml_escape(val)));
        }
    };
    push_tag(&mut parts, "법령해석일련번호", &rec.serial, false);
    push_tag(&mut parts, "안건명", &rec.title, true);
    push_tag(&mut parts, "안건번호", &rec.doc_no, true);
    push_tag(&mut parts, "해석일자", &rec.date, false);
    push_tag(&mut parts, "해석기관코드", &rec.org_code, false);
    push_tag(&mut parts, "해석기관명", &rec.org_name, false);
    push_tag(&mut parts, "질의기관코드", &rec.inq_code, false);
    push_tag(&mut parts, "질의기관명", &rec.inq_name, false);
    push_tag(&mut parts, "관리기관코드", &rec.org_code, false);
    push_tag(&mut parts, "등록일시", &rec.reg_dt, false);
    push_tag(&mut parts, "질의요지", &rec.gist, true);
    push_tag(&mut parts, "회답", &rec.reply, true);
    push_tag(&mut parts, "이유", &rec.reason, true);
    push_tag(&mut parts, "관련법령", &rec.refs, true);
    push_tag(&mut parts, "데이터기준일시", &rec.data_date, false);
    parts.push_str("</CgmExpcService>");
    parts
}

/// 고유 임시 이름 + `O_EXCL` + fsync 로 쓴다. 고정 `.part` 이름을 미리 심볼릭 링크로 두는
/// 공격이나 같은 디렉터리의 동시 쓰기에서 링크 대상을 자르지 않는다 (#767).
#[allow(dead_code)]
pub fn write_xml_atomic(out_path: &Path, xml_text: &str) -> Result<()> {
    crate::fsutil::atomic_write(out_path, xml_text.as_bytes())
}

pub fn extract_dcm_id(text: &str) -> Option<String> {
    static RX: OnceLock<Regex> = OnceLock::new();
    let rx = RX.get_or_init(|| Regex::new(r"ntstDcmId=(\d+)").unwrap());
    rx.captures(text).map(|c| c[1].to_string())
}

pub fn make_nts_client() -> Result<Client> {
    let policy = Policy::custom(|attempt| {
        let url = attempt.url().as_str();
        if url.contains("ntstDcmId=") || url.contains("taxlaw.nts.go.kr") {
            attempt.stop()
        } else if attempt.previous().len() >= 5 {
            attempt.stop()
        } else {
            attempt.follow()
        }
    });
    #[cfg_attr(not(test), allow(unused_mut))]
    let mut builder = Client::builder()
        .redirect(policy)
        .timeout(Duration::from_secs(30));
    #[cfg(test)]
    {
        builder = builder.no_proxy();
    }
    Ok(builder.build()?)
}

#[allow(dead_code)]
pub fn is_valid_nts_xml(path: &Path, expected_root: &str) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    is_valid_nts_xml_bytes(&bytes, expected_root)
}

/// XML 1.0 Char (klaw-xml dom.rs `is_xml_char` 와 동일 범위)
fn is_xml_char(c: char) -> bool {
    matches!(c as u32, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
}

/// quick-xml 0.42 부터 `&...;` 는 `Event::GeneralRef` 로 따로 온다. 정의된 XML 엔티티 다섯 개와
/// XML Char 인 문자 참조(`&#N;`·`&#xH;`)만 풀고, `&#1;` 같은 비-XML 문자 참조와 미정의
/// 엔티티는 오류로 돌려준다 (dom.rs GeneralRef 처리와 같은 판정).
fn resolve_general_ref(r: &quick_xml::events::BytesRef) -> std::result::Result<String, String> {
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

#[allow(dead_code)]
pub fn is_valid_nts_xml_bytes(bytes: &[u8], expected_root: &str) -> bool {
    if bytes.len() < 40 {
        return false;
    }
    let mut trimmed = bytes;
    if trimmed.starts_with(&[0xEF, 0xBB, 0xBF]) {
        trimmed = &trimmed[3..];
    }
    let mut reader = Reader::from_reader(trimmed);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut root_seen: Option<String> = None;
    let mut root_closed = false;
    let mut has_child_element = false;
    let mut stack: Vec<String> = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name().as_ref().to_owned();
                if stack.is_empty() {
                    // 복수 루트 XML 거부 (#708)
                    if root_seen.is_some() || root_closed || name != expected_root {
                        return false;
                    }
                    root_seen = Some(name.clone());
                } else {
                    has_child_element = true;
                }
                stack.push(name);
            }
            Ok(Event::Empty(_)) => {
                // 빈 단일 루트(`<PrecService/>`) 및 루트 밖 빈 태그 거부 (#708)
                if stack.is_empty() {
                    return false;
                }
                has_child_element = true;
            }
            Ok(Event::End(e)) => {
                let end_name = e.name().as_ref().to_owned();
                match stack.pop() {
                    Some(open) if open == end_name => {
                        if stack.is_empty() {
                            root_closed = true;
                        }
                    }
                    _ => return false,
                }
            }
            Ok(Event::Text(t)) => {
                if stack.is_empty()
                    && t.as_ref().chars().any(|c| !c.is_ascii_whitespace())
                {
                    return false;
                }
            }
            Ok(Event::GeneralRef(r)) => {
                // 루트 밖 엔티티 참조는 비공백 글자다 (quick-xml 0.42 부터 Text 와 분리돼 온다).
                // 루트 안에서도 실제로 풀어 봐야 `&#1;` 같은 비-XML 문자 참조와 미정의
                // 엔티티가 구조 검증을 통과하지 못한다.
                if stack.is_empty() || resolve_general_ref(&r).is_err() {
                    return false;
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => return false,
            _ => {}
        }
        buf.clear();
    }
    root_seen.as_deref() == Some(expected_root)
        && root_closed
        && stack.is_empty()
        && has_child_element
}

/// 루트의 직계 자식 `tag` 요소에 담긴 텍스트를 돌려준다 (#14, 스테이징 XML 신원 대조).
/// 요소가 없거나, 비어 있거나, 중첩 요소를 품고 있으면 `None`.
/// 같은 태그가 직계 자식으로 둘 이상이면 첫 번째 값만 취한다(`xml_util::validate_body_xml` 의
/// `vals[0]` 규칙과 같다).
fn root_direct_child_text(bytes: &[u8], tag: &str) -> Option<String> {
    let mut trimmed = bytes;
    if trimmed.starts_with(&[0xEF, 0xBB, 0xBF]) {
        trimmed = &trimmed[3..];
    }
    let mut reader = Reader::from_reader(trimmed);
    reader.config_mut().trim_text(false);
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    let mut active = false;
    let mut text = String::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name().as_ref().to_owned();
                if stack.len() == 1 && !active && name == tag {
                    active = true;
                    text.clear();
                } else if active && stack.len() >= 2 {
                    return None;
                }
                stack.push(name);
            }
            Ok(Event::Empty(e)) => {
                let name = e.name().as_ref().to_owned();
                if stack.len() == 1 && !active && name == tag {
                    return Some(String::new());
                }
                if active && !stack.is_empty() {
                    return None;
                }
            }
            Ok(Event::Text(t)) => {
                if active && stack.len() == 2 {
                    let s: &str = t.as_ref();
                    text.push_str(s);
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if active && stack.len() == 2 {
                    match resolve_general_ref(&r) {
                        Ok(s) => text.push_str(&s),
                        Err(_) => return None,
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if active && stack.len() == 2 {
                    let s: &str = e.as_ref();
                    text.push_str(s);
                }
            }
            Ok(Event::End(_)) => {
                stack.pop();
                if active && stack.len() == 1 {
                    return Some(text.trim().to_string());
                }
            }
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
    None
}

/// 이미 있는 NTS 스테이징 XML 을 완료로 보고 건너뛰어도 되는지 검증한다 (#14).
/// 루트 이름과 자식 존재만 보던 종전 검사에 더해, 루트 직계 자식인 일련번호 태그
/// (`serial_tag`)의 값이 요청한 `expected_serial` 과 같아야 한다. 다른 사건의 본문이
/// 요청 serial 이름으로 저장된 것을 완료로 세면 침묵 오염이 남는다(INV-03, INV-04).
#[allow(dead_code)]
pub fn is_valid_nts_staged_xml(
    path: &Path,
    expected_root: &str,
    serial_tag: &str,
    expected_serial: &str,
) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    if !is_valid_nts_xml_bytes(&bytes, expected_root) {
        return false;
    }
    root_direct_child_text(&bytes, serial_tag)
        .is_some_and(|got| !got.is_empty() && got == expected_serial.trim())
}

fn looks_like_error_html(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "service unavailable",
        "bad gateway",
        "gateway timeout",
        "access denied",
        "too many requests",
        "internal server error",
        "403 forbidden",
        "502 bad gateway",
        "503 service",
        "504 gateway",
        "시스템 점검",
        "일시적인 오류",
        "오류가 발생",
        "비정상적인 접근",
        "요청하신 페이지를 찾을 수 없",
        "잠시 후 다시",
    ];
    PATTERNS.iter().any(|p| lower.contains(p))
}

/// NTS 응답 본문 상한 (#910). 다른 XML 경로의 64MB 상한과 같은 값이다.
const MAX_NTS_BODY_BYTES: usize = 64 * 1024 * 1024;

/// 응답 본문을 상한까지만 읽는다 (#910). 압축 응답은 reqwest 가 풀어 주므로 이 상한은 풀린 바이트에 건다.
/// Content-Type 의 charset 라벨. 없거나 읽을 수 없으면 None(UTF-8 로 본다).
fn charset_label(resp: &reqwest::Response) -> Option<String> {
    let ct = resp.headers().get(reqwest::header::CONTENT_TYPE)?.to_str().ok()?;
    for part in ct.split(';').skip(1) {
        let part = part.trim();
        if let Some(v) = part.strip_prefix("charset=").or_else(|| part.strip_prefix("Charset=")) {
            return Some(v.trim().trim_matches('"').to_string());
        }
    }
    None
}

async fn read_capped_text_with_limit(mut resp: reqwest::Response, limit: usize) -> Result<String> {
    // 비-UTF-8 charset(EUC-KR 등) 응답의 한글 패턴 매칭이 깨지지 않도록
    // 선언된 charset 으로 디코딩한다. 라벨이 없거나 모르는 값이면 UTF-8 손실 변환이다.
    let encoding = charset_label(&resp)
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    if let Some(len) = resp.content_length() {
        if len as u64 > limit as u64 {
            return Err(anyhow!("response declares {len} bytes (limit {limit})"));
        }
    }
    let mut out: Vec<u8> = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if out.len() + chunk.len() > limit {
                    return Err(anyhow!("response exceeds {limit} bytes"));
                }
                out.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => return Err(anyhow!("response read failed: {e}")),
        }
    }
    Ok(decode_body(encoding, out))
}

/// 본문 바이트를 선언된 charset 으로 디코딩한다 (#910).
/// UTF-8 이고 유효한 바이트열이면 버퍼를 그대로 재사용해 최대 64MB 본문이
/// 복사본까지 두 배로 잡히지 않게 한다. BOM 제거와 깨진 바이트열의
/// 대체 문자 처리는 종전 `encoding_rs` 디코딩과 같게 유지한다.
fn decode_body(encoding: &'static encoding_rs::Encoding, out: Vec<u8>) -> String {
    // UTF-16 BOM 이 있으면 encoding_rs 가 인코딩을 바꿔 읽으므로 그 경로는 맡긴다.
    let utf16_bom = out.starts_with(&[0xFF, 0xFE]) || out.starts_with(&[0xFE, 0xFF]);
    if encoding == encoding_rs::UTF_8 && !utf16_bom {
        return match String::from_utf8(out) {
            Ok(mut s) => {
                if s.starts_with('\u{feff}') {
                    s.drain(..'\u{feff}'.len_utf8());
                }
                s
            }
            Err(e) => encoding.decode(e.as_bytes()).0.into_owned(),
        };
    }
    encoding.decode(&out).0.into_owned()
}

async fn read_capped_text(resp: reqwest::Response) -> Result<String> {
    read_capped_text_with_limit(resp, MAX_NTS_BODY_BYTES).await
}

pub async fn resolve_dcm_id(
    client: &Client,
    law_prec_url: &str,
    serial: &str,
    limiter: &RateLimiter,
) -> Result<Option<String>> {
    limiter.acquire().await;
    let base = law_prec_url.trim_end_matches('?');
    let url = format!("{base}?precSeq={serial}&mode=0");
    let resp = client.get(&url).header("User-Agent", UA).send().await?;
    let status = resp.status();
    if status.is_redirection() {
        if let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) {
            return Ok(extract_dcm_id(loc));
        }
        return Ok(None);
    }
    if !status.is_success() {
        return Err(anyhow!("HTTP {status} from {url}"));
    }
    let final_url = resp.url().to_string();
    if let Some(id) = extract_dcm_id(&final_url) {
        return Ok(Some(id));
    }
    let body = read_capped_text(resp).await?;
    if let Some(id) = extract_dcm_id(&body) {
        return Ok(Some(id));
    }
    if looks_like_error_html(&body) {
        return Err(anyhow!("error or empty HTML response from {url}"));
    }
    Ok(None)
}

pub async fn fetch_detail(
    client: &Client,
    action_url: &str,
    dcm_id: &str,
    limiter: &RateLimiter,
) -> Result<Value> {
    limiter.acquire().await;
    let param = json!({"dcmDVO": {"ntstDcmId": dcm_id, "mode": "0"}}).to_string();
    let form = [("actionId", ACTION_ID), ("paramData", param.as_str())];
    let resp = client
        .post(action_url)
        .header("User-Agent", UA)
        .form(&form)
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(anyhow!("HTTP {status} from {action_url}"));
    }
    let text = read_capped_text(resp).await?;
    Ok(serde_json::from_str(&text)?)
}

fn extract_html_content(action_obj: &Value) -> String {
    let body_html = action_obj
        .get("dcmHwpEditorDVOList")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter().find_map(|it| {
                if it.get("dcmFleTy").and_then(Value::as_str) == Some("html") {
                    it.get("dcmFleByte")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                } else {
                    None
                }
            })
        })
        .unwrap_or("");
    html_to_text(body_html)
}

fn extract_refs(action_obj: &Value) -> String {
    action_obj
        .get("dcmRltnStttList")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|it| it.get("ntstTextNm").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("<br/>")
        })
        .unwrap_or_default()
}

/// 응답 신원(`dcmDVO.ntstDcmId`)을 숫자 문자열로 정규화한다. 선행 0 차이는
/// 같은 식별자로 보되, 빈 값·비숫자·불리언·실수는 신원 없음으로 접는다 (#14).
fn normalized_dcm_id(value: &Value) -> Option<String> {
    let raw = match value {
        Value::String(text) => text.trim().to_string(),
        Value::Number(num) => num.as_u64()?.to_string(),
        _ => return None,
    };
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let stripped = raw.trim_start_matches('0');
    Some(if stripped.is_empty() { "0" } else { stripped }.to_string())
}

/// 응답이 요청한 `dcm_id` 의 문서인지 대조한다. 신원 부재·불일치는 모두 거짓이라
/// 타 사건 본문이 요청 serial 로 저장되는 침묵 오염을 막는다 (#14, INV-04).
/// 신원 불일치 사유. 기대 신원만이 아니라 실제 응답 신원(없으면 `missing`)까지
/// 남겨야 반복 증거 대조와 원인 분류가 가능하다 (#14).
fn identity_mismatch_msg(dvo: &Value, requested_dcm_id: &str) -> String {
    let got = dvo
        .get("ntstDcmId")
        .and_then(normalized_dcm_id)
        .unwrap_or_else(|| "missing".to_string());
    format!("nts identity mismatch: expected ntstDcmId {requested_dcm_id}, got {got}")
}

fn identity_matches(dvo: &Value, requested_dcm_id: &str) -> bool {
    let Some(expected) = normalized_dcm_id(&Value::String(requested_dcm_id.to_string())) else {
        return false;
    };
    dvo.get("ntstDcmId")
        .and_then(normalized_dcm_id)
        .is_some_and(|actual| actual == expected)
}

pub fn parse_prec_response(
    serial: &str,
    dcm_id: String,
    data: &Value,
    evt: Option<&EvtInfo>,
) -> PrecRecord {
    if data.get("status").and_then(Value::as_str) != Some("SUCCESS") {
        let msg = data
            .get("message")
            .map(|v| v.to_string())
            .unwrap_or_default();
        return PrecRecord {
            serial: serial.to_string(),
            status: STATUS_API_FAIL.to_string(),
            msg: msg.chars().take(80).collect(),
            ntst_dcm_id: dcm_id,
            title: String::new(),
            case_no: String::new(),
            date: String::new(),
            court: String::new(),
            r#type: String::new(),
            evt_kind: String::new(),
            evt_kind_code: String::new(),
            gist: String::new(),
            refs: String::new(),
            ref_precs: String::new(),
            content: String::new(),
            xml: String::new(),
        };
    }

    let a = data
        .get("data")
        .and_then(|d| d.get(ACTION_ID))
        .cloned()
        .unwrap_or(Value::Null);
    let dvo = a.get("dcmDVO").cloned().unwrap_or(Value::Null);
    if !identity_matches(&dvo, &dcm_id) {
        return PrecRecord {
            serial: serial.to_string(),
            status: STATUS_IDENTITY_MISMATCH.to_string(),
            msg: identity_mismatch_msg(&dvo, &dcm_id),
            ntst_dcm_id: dcm_id,
            title: String::new(),
            case_no: String::new(),
            date: String::new(),
            court: String::new(),
            r#type: String::new(),
            evt_kind: String::new(),
            evt_kind_code: String::new(),
            gist: String::new(),
            refs: String::new(),
            ref_precs: String::new(),
            content: String::new(),
            xml: String::new(),
        };
    }
    let content = extract_html_content(&a);
    let case_no = dvo
        .get("ntstDcmDscmCntn")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let court = case_no
        .split('-')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    let cl_cd = dvo
        .get("ntstDcmClCd")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let dcs_cd = dvo
        .get("ntstDcmDcsClCd")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let doc_type = if cl_cd == "09" {
        dcs_label(dcs_cd).to_string()
    } else {
        cl_cd_label(&cl_cd)
            .map(str::to_string)
            .unwrap_or(cl_cd.clone())
    };
    let refs = extract_refs(&a);
    let ref_precs = a
        .get("trilPsagList")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|it| it.get("ntstDcmDscmCntn").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != case_no)
                .collect::<Vec<_>>()
                .join("<br/>")
        })
        .unwrap_or_default();

    let mut rec = PrecRecord {
        serial: serial.to_string(),
        status: if content.is_empty() {
            STATUS_EMPTY.to_string()
        } else {
            STATUS_OK.to_string()
        },
        msg: String::new(),
        ntst_dcm_id: dcm_id,
        title: dvo
            .get("ntstDcmTtl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        case_no,
        date: normalize_yyyymmdd(
            dvo.get("ntstDcmRgtDt")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ),
        court,
        r#type: doc_type,
        evt_kind: evt.map(|e| e.kind_name.clone()).unwrap_or_default(),
        evt_kind_code: evt.map(|e| e.kind_code.clone()).unwrap_or_default(),
        gist: dvo
            .get("ntstDcmGistCntn")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string(),
        refs,
        ref_precs,
        content,
        xml: String::new(),
    };
    rec.xml = build_prec_xml(&rec);
    rec
}

pub fn parse_cgm_expc_response(
    serial: &str,
    dcm_id: String,
    data: &Value,
    meta: &CgmMeta,
) -> CgmExpcRecord {
    if data.get("status").and_then(Value::as_str) != Some("SUCCESS") {
        let msg = data
            .get("message")
            .map(|v| v.to_string())
            .unwrap_or_default();
        return CgmExpcRecord {
            serial: serial.to_string(),
            status: STATUS_API_FAIL.to_string(),
            msg: msg.chars().take(80).collect(),
            ntst_dcm_id: dcm_id,
            title: String::new(),
            doc_no: String::new(),
            date: String::new(),
            org_code: String::new(),
            org_name: String::new(),
            inq_code: String::new(),
            inq_name: String::new(),
            reg_dt: String::new(),
            gist: String::new(),
            reply: String::new(),
            reason: String::new(),
            refs: String::new(),
            data_date: String::new(),
            xml: String::new(),
        };
    }

    let a = data
        .get("data")
        .and_then(|d| d.get(ACTION_ID))
        .cloned()
        .unwrap_or(Value::Null);
    let dvo = a.get("dcmDVO").cloned().unwrap_or(Value::Null);
    if !identity_matches(&dvo, &dcm_id) {
        return CgmExpcRecord {
            serial: serial.to_string(),
            status: STATUS_IDENTITY_MISMATCH.to_string(),
            msg: identity_mismatch_msg(&dvo, &dcm_id),
            ntst_dcm_id: dcm_id,
            title: String::new(),
            doc_no: String::new(),
            date: String::new(),
            org_code: String::new(),
            org_name: String::new(),
            inq_code: String::new(),
            inq_name: String::new(),
            reg_dt: String::new(),
            gist: String::new(),
            reply: String::new(),
            reason: String::new(),
            refs: String::new(),
            data_date: String::new(),
            xml: String::new(),
        };
    }
    let html_content = extract_html_content(&a);
    let gist = dvo
        .get("ntstDcmGistCntn")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let rply_cntn = dvo
        .get("ntstDcmRplyCntn")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let (reply, reason) = if !rply_cntn.is_empty() {
        (rply_cntn, html_content)
    } else {
        (html_content, String::new())
    };
    let has_body = !reply.is_empty() || !reason.is_empty() || !gist.is_empty();

    let title = dvo
        .get("ntstDcmTtl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(meta.name.trim())
        .to_string();
    let doc_no = dvo
        .get("ntstDcmDscmCntn")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(meta.kind.trim())
        .to_string();
    let raw_date = dvo
        .get("ntstDcmRgtDt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(meta.eff.trim());
    let date = normalize_yyyymmdd(raw_date);
    let raw_reg = dvo
        .get("frsRgtDtm")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&date);
    let reg_dt = normalize_yyyymmdd(raw_reg);
    let data_date = if !meta.data_date.is_empty() {
        normalize_yyyymmdd(&meta.data_date)
    } else {
        reg_dt.clone()
    };

    let mut rec = CgmExpcRecord {
        serial: serial.to_string(),
        status: if has_body {
            STATUS_OK.to_string()
        } else {
            STATUS_EMPTY.to_string()
        },
        msg: String::new(),
        ntst_dcm_id: dcm_id,
        title,
        doc_no,
        date,
        org_code: meta.org_code.clone(),
        org_name: meta.org_name.clone(),
        inq_code: meta.inq_code.clone(),
        inq_name: meta.inq_name.clone(),
        reg_dt,
        gist,
        reply,
        reason,
        refs: extract_refs(&a),
        data_date,
        xml: String::new(),
    };
    rec.xml = build_cgm_expc_xml(&rec);
    rec
}

pub async fn scrape_prec_one(
    client: &Client,
    cfg: &NtsEndpointConfig,
    serial: &str,
    evt: Option<&EvtInfo>,
    limiter: &RateLimiter,
) -> Result<PrecRecord> {
    let Some(dcm_id) = resolve_dcm_id(client, &cfg.law_prec_url, serial, limiter).await? else {
        return Ok(PrecRecord {
            serial: serial.to_string(),
            status: STATUS_NO_DCM_ID.to_string(),
            msg: String::new(),
            ntst_dcm_id: String::new(),
            title: String::new(),
            case_no: String::new(),
            date: String::new(),
            court: String::new(),
            r#type: String::new(),
            evt_kind: String::new(),
            evt_kind_code: String::new(),
            gist: String::new(),
            refs: String::new(),
            ref_precs: String::new(),
            content: String::new(),
            xml: String::new(),
        });
    };
    let data = fetch_detail(client, &cfg.action_url, &dcm_id, limiter).await?;
    Ok(parse_prec_response(serial, dcm_id, &data, evt))
}

pub async fn scrape_cgm_expc_one(
    client: &Client,
    cfg: &NtsEndpointConfig,
    serial: &str,
    dcm_id: &str,
    meta: &CgmMeta,
    limiter: &RateLimiter,
) -> Result<CgmExpcRecord> {
    let data = fetch_detail(client, &cfg.action_url, dcm_id, limiter).await?;
    Ok(parse_cgm_expc_response(serial, dcm_id.to_string(), &data, meta))
}

/// Scans cached `prec/list/page_*.xml` files to build a `serial -> EvtInfo` map.
#[allow(dead_code)]
pub fn load_prec_evt_map_from_list_dir(list_dir: &Path) -> HashMap<String, EvtInfo> {
    let mut map = HashMap::new();
    let Ok(entries) = fs::read_dir(list_dir) else {
        return map;
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().and_then(|s| s.to_str()) == Some("xml")
                && p.file_name()
                    .and_then(|s| s.to_str())
                    .map(|s| s.starts_with("page_"))
                    .unwrap_or(false)
        })
        .collect();
    paths.sort();

    let mut buf = Vec::new();
    for p in paths {
        let Ok(bytes) = fs::read(&p) else {
            continue;
        };
        let mut reader = Reader::from_reader(bytes.as_slice());
        reader.config_mut().trim_text(false);
        let mut depth = 0usize;
        let mut in_item = false;
        let mut active_tag: Option<String> = None;
        let mut active_text = String::new();
        let mut serial = String::new();
        let mut kind_name = String::new();
        let mut kind_code = String::new();
        // 필드 안 참조 해소가 실패한 항목은 잘린 값으로 맵에 넣지 않는다.
        let mut item_invalid = false;

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => {
                    let tag = e.name().as_ref().to_owned();
                    if depth == 1 && tag == "prec" {
                        in_item = true;
                        serial.clear();
                        kind_name.clear();
                        kind_code.clear();
                        item_invalid = false;
                    } else if in_item && depth == 2 {
                        active_tag = Some(tag);
                        active_text.clear();
                    }
                    depth += 1;
                }
                Ok(Event::Text(e)) => {
                    if in_item && depth == 3 && active_tag.is_some() {
                        active_text.push_str(e.as_ref());
                    }
                }
                Ok(Event::GeneralRef(r)) => {
                    if in_item && depth == 3 && active_tag.is_some() {
                        match resolve_general_ref(&r) {
                            Ok(t) => active_text.push_str(&t),
                            // 미정의 엔티티·비-XML 문자 참조를 조용히 버리고 앞뒤 텍스트만
                            // 이어 붙이면 잘린 serial/종류 값이 정상 항목처럼 맵에 들어간다.
                            // 이 항목만 제외하고 나머지 항목·파일 스캔은 계속한다.
                            Err(_) => item_invalid = true,
                        }
                    }
                }
                Ok(Event::CData(e)) => {
                    if in_item && depth == 3 && active_tag.is_some() {
                        active_text.push_str(e.as_ref());
                    }
                }
                Ok(Event::End(_)) => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    if in_item && depth == 2 {
                        if let Some(t) = active_tag.take() {
                            let val = active_text.trim().to_string();
                            match t.as_str() {
                                "판례일련번호" => serial = val,
                                "사건종류명" => kind_name = val,
                                "사건종류코드" => kind_code = val,
                                _ => {}
                            }
                        }
                    } else if in_item && depth == 1 {
                        if !item_invalid
                            && !serial.is_empty()
                            && (!kind_name.is_empty() || !kind_code.is_empty())
                        {
                            map.insert(
                                serial.clone(),
                                EvtInfo {
                                    kind_name: kind_name.clone(),
                                    kind_code: kind_code.clone(),
                                },
                            );
                        }
                        in_item = false;
                    }
                }
                Ok(Event::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_to_text_strips_tags_and_entities() {
        let html = "<style>.a{color:red}</style><p>제1조 &amp; 제2조<br/>판결&nbsp;요지</p><div>&#65;&#x42;</div>";
        assert_eq!(html_to_text(html), "제1조 & 제2조\n판결 요지\nAB");
    }

    #[test]
    fn html_to_text_keeps_br_attrs_and_table_cell_boundaries() {
        // 양성: 속성 붙은 <br> 은 줄바꿈, 셀 경계는 탭, 빈 셀은 열 위치를 지킨다 (#14).
        let html = "<p>첫줄<br class=\"x\">둘째줄<BR/>셋째줄</p>\
            <table><tr><td>가 나</td><td></td><th>다</th></tr>\
            <tr><td></td><td>2</td><td>3</td></tr>\
            <tr><td>7</td><td></td></tr></table>";
        assert_eq!(
            html_to_text(html),
            "첫줄\n둘째줄\n셋째줄\n가 나\t\t다\n\t2\t3\n7\t"
        );
        // 음성: <brx> 는 줄바꿈이 아니고, 원본 탭은 셀 경계로 승격되지 않는다.
        assert_eq!(html_to_text("<p>가<brx>나\t다</p>"), "가 나 다");
    }

    #[test]
    fn html_to_text_unescapes_uppercase_entities_once() {
        // 양성: 대문자 이름 엔티티도 푼다 (#14).
        assert_eq!(
            html_to_text("<p>&LT;주문&GT; &AMP; &QUOT;인용&QUOT;&NBSP;끝</p>"),
            "<주문> & \"인용\" 끝"
        );
        // 음성: 이중 이스케이프는 한 번만 풀고, 모르는 엔티티는 그대로 둔다.
        assert_eq!(html_to_text("<p>&amp;LT; &unknown;</p>"), "&LT; &unknown;");
        // 숫자 참조 탭은 셀 경계로 둔갑하지 않는다 (리뷰 BLK-1).
        assert_eq!(html_to_text("<p>a&#9;b&#x9;c</p>"), "a b c");
        assert_eq!(
            html_to_text("<table><tr><td>a&#9;b</td><td>c</td></tr></table>"),
            "a b\tc"
        );
    }

    #[test]
    fn html_to_text_strips_unclosed_and_mismatched_script_style() {
        // 양성: 짝 맞는 script/style 은 본문째 사라지고 뒤 본문은 남는다.
        assert_eq!(
            html_to_text("<script>var a=1;</script>본문<style>.a{}</style>끝"),
            "본문 끝"
        );
        // 음성(누출 금지): 닫히지 않은 script 본문은 텍스트로 남지 않는다 (#14).
        assert_eq!(html_to_text("앞<script>var secret=1;"), "앞");
        assert_eq!(html_to_text("앞<style>.a{color:red}"), "앞");
        // 짝이 틀린 닫힘은 본문을 끝내지 않는다: </style> 뒤도 script 본문이다.
        assert_eq!(
            html_to_text("앞<script>코드</style>누출</script>뒤"),
            "앞 뒤"
        );
        // <scriptx> 는 script 가 아니므로 본문이 남는다.
        assert_eq!(html_to_text("<scriptx>본문</scriptx>"), "본문");
        // 이름 확장 닫힘 </scriptx> 도 짝이 아니므로 본문이 새지 않는다 (리뷰 NB-1).
        assert_eq!(html_to_text("<script>a</scriptx>누출</script>뒤"), "뒤");
        assert_eq!(html_to_text("<style>a</stylex>누출</style>뒤"), "뒤");
        // 주석 안의 script 토큰은 문서 뒤쪽을 자르지 않는다 (리뷰 NB-2).
        assert_eq!(html_to_text("<!-- <script> -->본문"), "본문");
        assert_eq!(html_to_text("앞<!-- <style> -->본문"), "앞 본문");
        // PI 안의 script 토큰도 마찬가지다 (리뷰 R2 NB-2).
        assert_eq!(html_to_text("<?pi <script> ?>본문"), "본문");
        // script 안의 닫히지 않은 <!-- 가 뒤쪽 --> 와 한 주석으로 삼켜져
        // 본문 전체가 유실되지 않는다 (리뷰 R2 BLK-1).
        assert_eq!(
            html_to_text("<script>\n<!--\nvar a=1;\n</script>\n<p>본문</p>\n<!-- footer -->"),
            "본문"
        );
        assert_eq!(
            html_to_text("<style>\n<!--\n.a{}\n</style>\n<p>본문</p>\n<!-- footer -->"),
            "본문"
        );
        assert_eq!(
            html_to_text("<p>앞</p><!-- a --><script><!--</script><p>본문</p><!-- b -->"),
            "앞\n본문"
        );
        assert_eq!(
            html_to_text("<script>var s = \"<!--\";</script><p>본문</p><!-- footer -->"),
            "본문"
        );
        // 구두점 확장 닫힘·열림도 짝이 아니다 (리뷰 R2 NB-1).
        assert_eq!(html_to_text("<script>a</script.foo>누출</script>뒤"), "뒤");
        assert_eq!(html_to_text("<script.foo>본문</script.foo>"), "본문");
    }

    #[test]
    fn html_to_text_ignores_comment_pi_literals_in_attribute_values() {
        // 양성: 속성값 안의 <!-- · <? 리터럴은 주석·PI 구간이 아니므로
        // 속성 조각이 남거나 뒤 본문이 잘리지 않는다 (#14 후속 NB-1).
        assert_eq!(html_to_text(r#"<a title="<?">본문</a>"#), "본문");
        assert_eq!(html_to_text(r#"<a title="<!--">본문</a>"#), "본문");
        assert_eq!(html_to_text("<a title='<?'>본문</a>"), "본문");
        assert_eq!(html_to_text("<a title='<!--'>본문</a>"), "본문");
        // 닫힘 토큰까지 속성값 안에 있어도 구간으로 삼키지 않는다.
        assert_eq!(html_to_text(r#"<a title="<!-- x -->">본문</a>"#), "본문");
        assert_eq!(html_to_text(r#"<a title="<?pi?>">본문</a>"#), "본문");
        // = 둘레 공백이 있어도 인용 속성값으로 인식한다.
        assert_eq!(html_to_text(r#"<a title = " <? " >본문</a>"#), "본문");
        // 같은 계열: 속성값 안의 <script> 리터럴도 script 구간이 아니다.
        assert_eq!(html_to_text(r#"<div title="<script>">본문</div>"#), "본문");
        // script 여는 태그의 속성값 안 닫힘 리터럴이 본문을 조기 종료하지 않는다.
        assert_eq!(
            html_to_text(r#"<script data-x="</script>">code</script>본문"#),
            "본문"
        );
        // 음성: 태그 밖의 실제 주석·PI·script 는 여전히 제거된다.
        assert_eq!(html_to_text("앞<!-- c -->본문<?pi x?>끝"), "앞 본문 끝");
        assert_eq!(
            html_to_text(r#"<a title="<?">본문</a><!-- c -->끝<script>x</script>마침"#),
            "본문 끝 마침"
        );
        // 인용 없는 속성값의 아포스트로피가 인용 시작으로 오인되지 않는다.
        assert_eq!(html_to_text("<a title=don't>본문</a>"), "본문");
        // 인용이 닫히지 않은 태그도 본문을 잃지 않는다.
        assert_eq!(html_to_text(r#"<a title="<?>본문"#), "본문");
        // 닫히지 않은 인용이 뒤쪽 태그·본문의 인용과 짝지어 본문을
        // 삼키지 않는다 (리뷰 BLK-1).
        assert_eq!(
            html_to_text(r#"<a title="unclosed>제1조 본문</a><p class="c">제2조</p>"#),
            "제1조 본문 제2조"
        );
        assert_eq!(
            html_to_text(r#"<a title="unclosed>제1조 "정의" 이 법에서</a>"#),
            "제1조 \"정의\" 이 법에서"
        );
        assert_eq!(
            html_to_text(
                r#"<style data-x="unclosed>.a{}</style>제1조 본문<p class="c">제2조</p>"#
            ),
            "제1조 본문 제2조"
        );
        // 인용 없는 URL 값 안의 =" 도 인용 시작으로 보지 않는다 (리뷰 BLK-1).
        assert_eq!(
            html_to_text(
                r#"<a href=https://example.com?q="test>제1조 본문</a><p class="c">제2조</p>"#
            ),
            "제1조 본문 제2조"
        );
        // 뒤에 다른 작은따옴표가 있어도 don't 의 아포스트로피는 리터럴이다.
        assert_eq!(
            html_to_text("<a title=don't>제1조</a><a title='x'>제2조</a>"),
            "제1조 제2조"
        );
        // script 속성값 안의 > 뒤 </script> 리터럴이 본문을 조기 종료하지 않는다.
        assert_eq!(
            html_to_text(r#"<script data-x="a > </script>">code</script>본문"#),
            "본문"
        );
        // > 뒤 본문 인용 부호를 건너뛴 닫히지 않은 인용도 본문을
        // 삼키지 않는다 (리뷰 R2 BLK-1).
        assert_eq!(
            html_to_text(r#"<a title="unclosed>제1조 "정의" 서술>제2조"#),
            "제1조 \"정의\" 서술>제2조"
        );
        assert_eq!(
            html_to_text("<a title='abc>제1조 '정의' 서술>제2조"),
            "제1조 '정의' 서술>제2조"
        );
        assert_eq!(
            html_to_text(r#"<td title="unclosed>셀 "인용" 내용>다음"#),
            "셀 \"인용\" 내용>다음"
        );
        // 비인용 값 안 <?·<!-- 구간 뒤 > 가 본문으로 새지 않는다.
        assert_eq!(html_to_text("<a title=<?pi?>>본문"), "본문");
        assert_eq!(html_to_text("<a title=<!--x-->>본문"), "본문");
        // 비인용 값 중간 < 뒤 첫 > 에서는 태그가 끝나 본문이 남는다.
        assert_eq!(html_to_text("<a title=x<b>본문 >제2조"), "본문 >제2조");
        assert_eq!(
            html_to_text("<table><tr><td id=a<b>셀 >다음</td><td>끝</td></tr></table>"),
            "셀 >다음\t끝"
        );
        // > 뒤 <tag> ... x=y 꼬리의 닫히지 않은 인용도 본문을 삼키지 않는다.
        assert_eq!(
            html_to_text(r#"<a title="u>제1조 <b> a=b">제2조"#),
            "제1조 a=b\">제2조"
        );
        assert_eq!(html_to_text("<a title='u>가 <b> a=b'>나"), "가 a=b'>나");
        // NB-1 구분 가능 부분집합: 닫는 인용 뒤 비 ASCII 본문·고립 인용 부호나
        // > 뒤 태그 뒤에 잔여 본문(`<b>x`)이 이어지면 첫 > 로 폴백해 본문을 보존한다.
        assert_eq!(
            html_to_text(r#"<a title="unclosed>제1조 " 정의 ">제2조"#),
            "제1조 \" 정의 \">제2조"
        );
        assert_eq!(
            html_to_text(r#"<a title="unclosed>제1조 " "정의">제2조"#),
            "제1조 \" \"정의\">제2조"
        );
        assert_eq!(
            html_to_text(r#"<a title="unclosed>제1조 " ">제2조"#),
            "제1조 \" \">제2조"
        );
        assert_eq!(
            html_to_text(r#"<a title="unclosed>제1조 " 1>제2조"#),
            "제1조 \" 1>제2조"
        );
        assert_eq!(
            html_to_text(r#"<a title="unclosed>제1조 " a!>제2조"#),
            "제1조 \" a!>제2조"
        );
        assert_eq!(
            html_to_text(r#"<a title="unclosed>제1조 <b>x" class="y">제2조</a>"#),
            "제1조 x\" class=\"y\">제2조"
        );
        // NB-1 양성 대조: 유효 ASCII 속성이 뒤따르는 정상 인용값은 그대로 태그로 제거된다.
        assert_eq!(
            html_to_text(r#"<a title="a > b " class="x" data-id="1" hidden>본문</a>"#),
            "본문"
        );
        // NB-2: 비인용 속성값 중간·연속 <?...?>·<!--...--> 리터럴도 > 를 누출하지 않되,
        // 닫히지 않은 <?unclosed>본문...<?other?> 가 뒤쪽 태그·본문을 삼키지는 않는다.
        assert_eq!(html_to_text("<a title=x<?pi?>y>본문</a>"), "본문");
        assert_eq!(html_to_text("<a title=x<!--x-->y>본문</a>"), "본문");
        assert_eq!(html_to_text("<a title=x<?pi?>>본문</a>"), "본문");
        assert_eq!(html_to_text("<a title=x<!--x-->>본문</a>"), "본문");
        assert_eq!(html_to_text("<a title=<!--a--><!--b-->>본문</a>"), "본문");
        assert_eq!(html_to_text("<a title=<!--a--><?b?>>본문</a>"), "본문");
        assert_eq!(html_to_text("<a title=<?a?><!--b-->>본문</a>"), "본문");
        assert_eq!(html_to_text("<a title=<<?pi?>>>본문</a>"), ">본문");
        assert_eq!(html_to_text("<a title=<?a >b?>>본문</a>"), "본문");
        assert_eq!(html_to_text("<a title=<!--a >b-->>본문</a>"), "본문");
        assert_eq!(
            html_to_text("<a title=x<?unclosed>제1조 <p>본문</p><?other?><p>제2조</p>"),
            "제1조 본문\n제2조"
        );
        // NB-3: 균형 잡힌 중첩 요소로 시작하거나 > 뒤 공백+닫힌 태그 리터럴만으로 끝나는
        // 정상 인용값은 조각 누출 없이 제거되고, 닫히지 않은 인용 반례는 본문을 보존한다.
        assert_eq!(
            html_to_text(r#"<div data-tooltip="<b>굵게</b> x=1 > 설명">본문</div>"#),
            "본문"
        );
        // BLK-1: script/style 시작 태그의 인용 속성값 안에 `</script …=…>`·`</style …=…>`
        // 리터럴이 있어도 시작 태그가 그 리터럴 너머로 늘어나 실제 닫힘을 놓치지 않는다.
        // 닫힘이 없는 (a) 단일 닫힌 태그 리터럴 꼬리 재현 입력은 base 와 같은 값으로 본문을 보존한다.
        assert_eq!(
            html_to_text(r#"<script data-x="a > </script x=1>">본문"#),
            "\">본문"
        );
        assert_eq!(
            html_to_text(r#"제1조 <script data-x="a > </script x=1>">제2조"#),
            "제1조 \">제2조"
        );
        assert_eq!(
            html_to_text(r#"<p>앞</p><script data-x="a > </script x=1>">뒤"#),
            "앞\n\">뒤"
        );
        assert_eq!(
            html_to_text(r#"<script data-x="a > </script x=1>">제1조 <p>본문</p>"#),
            "\">제1조 본문"
        );
        assert_eq!(
            html_to_text(r#"<style data-x="a > </style x=1>">제1조 <p>본문</p>"#),
            "\">제1조 본문"
        );
        assert_eq!(
            html_to_text(r#"<SCRIPT DATA-X="a > </SCRIPT X=1>">본문"#),
            "\">본문"
        );
        assert_eq!(
            html_to_text(r#"<script data-x="a > </script x=1>" data-y="b">본문"#),
            "\" data-y=\"b\">본문"
        );
        // BLK-1 (b): `</style>`(inner 6바이트)은 길이 비교 `>= 7` 에서 빠지던 off-by-one.
        assert_eq!(
            html_to_text(r#"<style data-x="a > <b> </style>">본문"#),
            "\">본문"
        );
        assert_eq!(
            html_to_text(r#"제1조 <style data-x="a > <b> </style>">제2조"#),
            "제1조 \">제2조"
        );
        assert_eq!(
            html_to_text(r#"<style data-x="a > <b> </style>">제1조 <p>본문</p>"#),
            "\">제1조 본문"
        );
        assert_eq!(
            html_to_text(r#"<style data-x="a > <b></style>">본문"#),
            "\">본문"
        );
        // 균형 잡힌 중첩 요소 뒤의 단일 `</style>` 꼬리(이름 5바이트)도 시작 태그로
        // 삼키지 않는다.
        assert_eq!(
            html_to_text(r#"<style data-x="<b>제1조</b> > </style>">본문"#),
            "\">본문"
        );
        // 일반 태그에서도 `</script …=…>`·`</style …=…>` 닫힘 리터럴 꼬리는 인정하지 않는다.
        assert_eq!(
            html_to_text(r#"<a title="a > </script x=1>">본문"#),
            "\">본문"
        );
        assert_eq!(
            html_to_text(r#"<a title="a > <b> </style>">본문"#),
            "\">본문"
        );
        // BLK-1 양성 대조: 실제 닫힘 태그가 뒤따르면 그 사이·뒤 본문이 모두 살아남는다.
        assert_eq!(
            html_to_text(r#"<script data-x="a > </script x=1>">code</script>본문"#),
            "\">code 본문"
        );
        assert_eq!(
            html_to_text(r#"<style data-x="a > <b> </style>">.a{}</style>본문"#),
            "\">.a{} 본문"
        );
        assert_eq!(
            html_to_text(r#"<script data-x="a > </script>">code</script>본문"#),
            "본문"
        );
        assert_eq!(
            html_to_text(r#"<style data-x="a > </style>">.a{}</style>본문"#),
            "본문"
        );
        // nb-1: HTML5 유효 속성명(`1x=1`·`한글=1`·`-x=1`·`.x=1`·`@x=1`)도 태그로 인식된다.
        assert_eq!(html_to_text(r#"<a title="a > b" 1x=1>본문"#), "본문");
        assert_eq!(html_to_text(r#"<a title="a > b" 한글=1>본문"#), "본문");
        assert_eq!(html_to_text(r#"<a title="a > b" -x=1>본문"#), "본문");
        assert_eq!(html_to_text(r#"<a title="a > b" .x=1>본문"#), "본문");
        assert_eq!(html_to_text(r#"<a title="a > b" @x=1>본문"#), "본문");
        assert_eq!(html_to_text(r#"<a title="a > b " 1x="1">본문"#), "본문");
        assert_eq!(html_to_text(r#"<a title="a > b " 한글="1">본문"#), "본문");
        // nb-1 음성 대조: 값 없는 비식별 속성명·고립 인용은 계속 폴백해 본문을 지킨다.
        assert_eq!(
            html_to_text(r#"<a title="unclosed>제1조 " 1>제2조"#),
            "제1조 \" 1>제2조"
        );
        assert_eq!(
            html_to_text(r#"<a title="unclosed>제1조 " a!>제2조"#),
            "제1조 \" a!>제2조"
        );
        // nb-2: `>` 뒤 <tag>텍스트 꼬리도 정상 인용값이면 태그로 인정해 조각을 남기지 않는다.
        assert_eq!(html_to_text(r#"<a title="a > <b>제1조">본문"#), "본문");
        assert_eq!(html_to_text(r#"<a title="a > <i> x">본문"#), "본문");
        assert_eq!(html_to_text(r#"<a title="a > <b> 제1조">본문"#), "본문");
        assert_eq!(
            html_to_text(r#"<a href="</style x=1><br>제2조">본문"#),
            "본문"
        );
        assert_eq!(html_to_text(r#"<a title="u>제1조 > <b>x">제2조"#), "제2조");
        // nb-2 음성 대조: 닫히지 않은 인용 뒤 속성·본문 조각은 계속 폴백한다.
        assert_eq!(
            html_to_text(r#"<a title="unclosed>제1조 <b>x" class="y">제2조</a>"#),
            "제1조 x\" class=\"y\">제2조"
        );
        // nb-3: 비인용 속성값 '시작'의 <?...?>·<!--...--> 리터럴은 뒤에 태그가 섞여도 소비한다.
        assert_eq!(html_to_text("<a title=<?a> <b?>>본문</a>"), "본문");
        assert_eq!(html_to_text("<a title=<!--a> <b-->>본문</a>"), "본문");
        assert_eq!(html_to_text("<a title=<?a>제1조 <b?>>본문</a>"), "본문");
        assert_eq!(html_to_text("<a title=<?a> <b?> y=1>본문</a>"), "본문");
        // nb-3 음성 대조(값 중간 리터럴이 태그를 가로지르는 경우)는 그대로 본문을 보존한다.
        assert_eq!(
            html_to_text("<a title=x<?unclosed>제1조 <p>본문</p><?other?><p>제2조</p>"),
            "제1조 본문\n제2조"
        );
        assert_eq!(html_to_text(r#"<a title="a > <b> <i>">본문</a>"#), "본문");
        assert_eq!(
            html_to_text(r#"<span data-html="<b>제1조</b> <a href='/x'>링크</a>">본문</span>"#),
            "본문"
        );
        // NB-3 음성 대조(본문 보존 우선): 짝 없는 > 뒤 본문이 있거나 중첩 요소가 깨진 닫히지 않은 인용은 폴백한다.
        assert_eq!(
            html_to_text(r#"<a title="unclosed><b>제1조</b> <a href='/x'>제2조</a>">제3조"#),
            "제1조 제2조 \">제3조"
        );
        assert_eq!(
            html_to_text(r#"<a title="unclosed>제1조 본문</a><br>">제2조"#),
            "제1조 본문\n\">제2조"
        );
        assert_eq!(
            html_to_text(r#"<a title="<b>제1조</b><p class="/c">제2조</p>"#),
            "제1조 제2조"
        );
        assert_eq!(
            html_to_text(r#"<script data-x="unclosed></script><br>">제2조"#),
            "\"\u{003e}제2조"
        );
    }

    #[test]
    fn html_to_text_accepts_empty_attribute_name_like_base() {
        // nb-4: 빈 속성명(`="a"`·`='a'`·`=a`) 뒤 인용값 안에 `>` 가 있어도
        // base(7e5a8a6)처럼 태그 끝을 찾아 잔여 속성 조각(`c">`)을 본문에 남기지 않는다.
        assert_eq!(
            html_to_text(r#"<div ="a" y="b > c">제1조</div>제2조"#),
            "제1조\n제2조"
        );
        assert_eq!(
            html_to_text(r#"<div data-x="<script>a" ="a" y="b > c">제1조</div>제2조"#),
            "제1조\n제2조"
        );
        assert_eq!(
            html_to_text(r#"<div ='a' y='b > c'>제1조</div>제2조"#),
            "제1조\n제2조"
        );
        assert_eq!(
            html_to_text(r#"<p ="a" title="x > y">제1조</p>제2조"#),
            "제1조\n제2조"
        );
        assert_eq!(
            html_to_text(r#"<div ="a" y="b > c">제1조 <b>강조</b></div>제2조"#),
            "제1조 강조\n제2조"
        );
        // 비인용 값·공백·빈 문자열·연속 `=` 변형과 다른 태그에서도 base 와 같다.
        assert_eq!(
            html_to_text(r#"<div =a y="b > c">제1조</div>제2조"#),
            "제1조\n제2조"
        );
        assert_eq!(
            html_to_text(r#"<div = "a" y="b > c">제1조</div>제2조"#),
            "제1조\n제2조"
        );
        assert_eq!(
            html_to_text(r#"<div ="" y="b > c">제1조</div>제2조"#),
            "제1조\n제2조"
        );
        assert_eq!(
            html_to_text(r#"<div =="a" y="b > c">제1조</div>제2조"#),
            "제1조\n제2조"
        );
        assert_eq!(
            html_to_text(r#"<div == y="b > c">제1조</div>제2조"#),
            "제1조\n제2조"
        );
        assert_eq!(
            html_to_text(r#"<span ="x" data-v="<b>1</b>">제1조</span>제2조"#),
            "제1조 제2조"
        );
        // 닫히지 않은 빈 속성명 인용은 base 처럼 첫 `>` 로 폴백해 본문을 지킨다.
        assert_eq!(
            html_to_text(r#"<div ='a" y="b > c">제1조</div>제2조"#),
            "c\">제1조\n제2조"
        );
    }

    #[test]
    fn html_to_text_attribute_name_byte_guards_hold() {
        // P-M4(nts.rs:480) 사멸용: `is_html5_attr_name_byte` 가 속성명 시작에서
        // 인용 부호·`<`·`>`·`/`·제어문자·공백을 거부해야 폴백 경로(본문 보존 우선)가
        // 유지된다. 각 제외 항목을 하나씩 풀면 아래 출력이 달라진다.
        assert_eq!(
            html_to_text(r#"<a title="unclosed>제1조 " "x=1">제2조"#),
            "제1조 \" \"x=1\">제2조"
        );
        assert_eq!(
            html_to_text(r#"<div '=2 y="b > c">제1조</div>제2조"#),
            "c\">제1조\n제2조"
        );
        assert_eq!(
            html_to_text(r#"<div <=2 y="b > c">제1조</div>제2조"#),
            "c\">제1조\n제2조"
        );
        assert_eq!(
            html_to_text(r#"<div 1x>=1 y="b > c">제1조</div>제2조"#),
            "=1 y=\"b > c\">제1조\n제2조"
        );
        assert_eq!(
            html_to_text(r#"<div 1x/y=1 y="b > c">제1조</div>제2조"#),
            "c\">제1조\n제2조"
        );
        assert_eq!(
            html_to_text("<div a=\"1\" \u{0001}x=1 y=\"b > c\">제1조</div>제2조"),
            "c\">제1조\n제2조"
        );
        assert_eq!(
            html_to_text(r#"<div 1 x=1 y="b > c">제1조</div>제2조"#),
            "c\">제1조\n제2조"
        );
    }

    #[test]
    fn html_to_text_inner_elem_scan_excludes_script_and_style() {
        // P-M6(nts.rs:436) 사멸용: 인용값 안 중첩 요소 스캔이 `script`/`style` 을
        // 제외해야 그 안의 `>` 를 본문 경계로 오인해 조각을 통째로 삼키지 않는다.
        assert_eq!(
            html_to_text(r#"<a title="<style>.a{}</style> a > b" class="c">본문</a>제1조"#),
            ".a{} a > b\" class=\"c\">본문 제1조"
        );
        assert_eq!(
            html_to_text(r#"<a title="<script>x</script> a > b" class="c">본문</a>제1조"#),
            "x a > b\" class=\"c\">본문 제1조"
        );
    }

    #[test]
    fn is_script_style_close_tag_matches_exact_name_boundary() {
        use super::is_script_style_close_tag;
        // `</style>` 는 inner 가 6바이트(`/style`)라 길이 비교 `>= 7` 에서 빠지던 경계.
        assert!(is_script_style_close_tag(b"/style"));
        assert!(is_script_style_close_tag(b"/STYLE"));
        assert!(is_script_style_close_tag(b"/script"));
        assert!(is_script_style_close_tag(b"/style x=1"));
        assert!(is_script_style_close_tag(b"/style/"));
        assert!(is_script_style_close_tag(b"/style "));
        // 이름 경계가 다르면 닫힘 태그가 아니다.
        assert!(!is_script_style_close_tag(b"/stylesheet"));
        assert!(!is_script_style_close_tag(b"/scriptx"));
        assert!(!is_script_style_close_tag(b"style"));
        assert!(!is_script_style_close_tag(b"/b"));
    }

    #[test]
    fn html_to_text_preserves_angle_bracket_text() {
        // 양성: < 뒤 공백·숫자·한글은 태그가 아닌 일반 텍스트다 (리뷰 R2 BLK-2).
        assert_eq!(html_to_text("<p>a < b > c</p>"), "a < b > c");
        assert_eq!(html_to_text("<p>기준 10 < 20 > 5 적용</p>"), "기준 10 < 20 > 5 적용");
        assert_eq!(html_to_text("a <> b"), "a <> b");
        assert_eq!(
            html_to_text("<table><tr><td>a < b > c</td><td>d</td></tr></table>"),
            "a < b > c\td"
        );
        // 음성: 실제 태그는 여전히 제거된다.
        assert_eq!(html_to_text("a <b> c"), "a c");
    }

    #[test]
    fn normalize_yyyymmdd_handles_dotted_and_compact() {
        assert_eq!(normalize_yyyymmdd("2022.02.15"), "20220215");
        assert_eq!(normalize_yyyymmdd("2022.8.29"), "20220829");
        assert_eq!(normalize_yyyymmdd("2022-8-5"), "20220805");
        assert_eq!(normalize_yyyymmdd("2022.8.29 12:30:00"), "20220829");
        assert_eq!(normalize_yyyymmdd("2022년 8월 5일"), "20220805");
        assert_eq!(normalize_yyyymmdd("20250119123456"), "20250119");
        assert_eq!(normalize_yyyymmdd("2025-05-24"), "20250524");
        // Positive controls: real leap days survive in both shapes.
        assert_eq!(normalize_yyyymmdd("2024.02.29"), "20240229");
        assert_eq!(normalize_yyyymmdd("20000229"), "20000229");
        // Korean trailing-period dates (same shape `kdocs::doc_date` accepts).
        assert_eq!(normalize_yyyymmdd("2025.01.19."), "20250119");
        assert_eq!(normalize_yyyymmdd("2024. 2. 29."), "20240229");
        assert_eq!(normalize_yyyymmdd("2025년 1월 19일."), "20250119");
        assert_eq!(normalize_yyyymmdd("2025. 1. 19. 12:30"), "20250119");
    }

    #[test]
    fn normalize_yyyymmdd_rejects_nonexistent_and_non_dates() {
        // Nonexistent calendar dates must not reach a date field.
        for raw in [
            "2026.02.30",
            "2023-02-29",
            "1900-02-29",
            "2026-04-31",
            "2026-13-01",
            "2026-00-10",
            "2026-01-00",
            "0000.01.01",
            "20260230",
            "20261301",
            "00000101",
            "99999999",
            // The trailing period does not excuse a nonexistent date.
            "2026.02.30.",
            "2025.02.29.",
            // Invalid time components invalidate the whole timestamp.
            "20250119246060",
            "2025-01-19 24:00:00",
            "2025-01-19 12:60:00",
            "2025.01.19. 24:00:00",
        ] {
            assert_eq!(normalize_yyyymmdd(raw), "", "raw={raw}");
        }
        // Arbitrary digit strings and non-date text are not salvaged.
        for raw in [
            "미정",
            "",
            "123456789",
            "1234567",
            // Digit strings longer than the exact compact shapes are not
            // dates even when their first eight digits are a real date.
            "202501191234567",
            "2025011912345",
            "202501191234567890",
            "사건20250119호",
            "12022.02.15",
            "2022.02.150",
            "2022.02.15abc",
            "2022년8월5일6",
            // Only separated dates take a trailing period: at most one, and
            // compact digit strings never do.
            "20250119.",
            "2025.01.19..",
            "2025.01.19.abc",
            "2025.01.19.12:30",
        ] {
            assert_eq!(normalize_yyyymmdd(raw), "", "raw={raw}");
        }
    }

    #[test]
    fn extract_dcm_id_parses_link() {
        let link = "https://taxlaw.nts.go.kr/qt/USEQTA002P.do?ntstDcmId=010000000000053861";
        assert_eq!(extract_dcm_id(link).as_deref(), Some("010000000000053861"));
        assert_eq!(extract_dcm_id("https://www.law.go.kr/"), None);
    }

    #[test]
    fn build_prec_xml_escapes_cdata_and_ctrl_chars() {
        let rec = PrecRecord {
            serial: "613735".into(),
            status: STATUS_OK.into(),
            msg: String::new(),
            ntst_dcm_id: "12345".into(),
            title: "법인세 부과처분 취소 ]]> 테스트".into(),
            case_no: "대법원-2023-두-1234".into(),
            date: "20240101".into(),
            court: "대법원".into(),
            r#type: "기각".into(),
            evt_kind: "세무".into(),
            evt_kind_code: "01".into(),
            gist: "요지\x07내용".into(),
            refs: "법인세법 제1조".into(),
            ref_precs: String::new(),
            content: "본문".into(),
            xml: String::new(),
        };
        let xml = build_prec_xml(&rec);
        assert!(xml.starts_with(r#"<?xml version="1.0" encoding="UTF-8"?><PrecService>"#));
        assert!(xml.contains("<법원종류코드>400201</법원종류코드>"));
        assert!(xml.contains("요지내용"));
        assert!(!xml.contains('\x07'));
        assert!(xml.contains("]]]]><![CDATA[>"));
    }

    #[test]
    fn parse_cgm_expc_response_builds_standard_xml() {
        let payload = json!({
            "status": "SUCCESS",
            "data": {
                "ASIQTB002PR01": {
                    "dcmDVO": {
                        "ntstDcmId": "010000000000053861",
                        "ntstDcmTtl": "연부연납이자율 적용여부",
                        "ntstDcmDscmCntn": "제도46014-11132",
                        "ntstDcmRgtDt": "2001.05.16",
                        "frsRgtDtm": "20250119",
                        "ntstDcmGistCntn": "질의요지 본문",
                        "ntstDcmRplyCntn": "회답 본문"
                    },
                    "dcmHwpEditorDVOList": [
                        {"dcmFleTy": "html", "dcmFleByte": "<p>상세 이유 본문</p>"}
                    ],
                    "dcmRltnStttList": [
                        {"ntstTextNm": "상속세 및 증여세법 제72조"}
                    ]
                }
            }
        });
        let meta = CgmMeta {
            org_code: "1210000".into(),
            org_name: "국세청".into(),
            ..Default::default()
        };
        let rec = parse_cgm_expc_response("196750", "010000000000053861".into(), &payload, &meta);
        assert_eq!(rec.status, STATUS_OK);
        assert!(rec.xml.starts_with(r#"<?xml version="1.0" encoding="UTF-8"?><CgmExpcService>"#));
        assert!(rec.xml.contains("<법령해석일련번호>196750</법령해석일련번호>"));
        assert!(rec.xml.contains("<해석일자>20010516</해석일자>"));
        assert!(rec.xml.contains("<해석기관코드>1210000</해석기관코드>"));
        assert!(rec.xml.contains("<해석기관명>국세청</해석기관명>"));
        assert!(rec.xml.contains("<질의요지><![CDATA[질의요지 본문]]></질의요지>"));
        assert!(rec.xml.contains("<회답><![CDATA[회답 본문]]></회답>"));
        assert!(rec.xml.contains("<이유><![CDATA[상세 이유 본문]]></이유>"));
        assert!(rec.xml.contains("<관련법령><![CDATA[상속세 및 증여세법 제72조]]></관련법령>"));
    }

    #[test]
    fn html_to_text_preserves_korean_angle_brackets() {
        let html = "<!-- 주석 --><p><주문> 원고의 청구를 기각한다.<br/><별표 1> 및 <별지 제1호서식> 참조</p>";
        assert_eq!(
            html_to_text(html),
            "<주문> 원고의 청구를 기각한다.\n<별표 1> 및 <별지 제1호서식> 참조"
        );
    }

    #[test]
    fn is_valid_nts_xml_bytes_rejects_truncated_and_wrong_root() {
        let ok_xml = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>1</판례정보일련번호></PrecService>"#.as_bytes();
        assert!(is_valid_nts_xml_bytes(ok_xml, "PrecService"));
        assert!(!is_valid_nts_xml_bytes(ok_xml, "CgmExpcService"));

        let truncated = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>1</판례정보일련번호>"#.as_bytes();
        assert!(!is_valid_nts_xml_bytes(truncated, "PrecService"));

        let html_err = format!("<html><body>{}</body></html>", "error ".repeat(50));
        assert!(!is_valid_nts_xml_bytes(html_err.as_bytes(), "PrecService"));

        // 빈 루트(`<PrecService/>`, `<PrecService></PrecService>`) 및 복수 루트 XML 거부 (#708)
        let empty_self = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService/>"#.as_bytes();
        assert!(!is_valid_nts_xml_bytes(empty_self, "PrecService"));
        let empty_pair = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService></PrecService>"#.as_bytes();
        assert!(!is_valid_nts_xml_bytes(empty_pair, "PrecService"));
        let multi_root = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><a>1</a></PrecService><PrecService><a>2</a></PrecService>"#.as_bytes();
        assert!(!is_valid_nts_xml_bytes(multi_root, "PrecService"));
    }

    #[test]
    fn is_valid_nts_staged_xml_requires_matching_serial() {
        let dir = std::env::temp_dir().join(format!("klaw_14_staged_id_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let prec = dir.join("101.xml");
        fs::write(
            &prec,
            r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>101</판례정보일련번호><사건명><![CDATA[A]]></사건명></PrecService>"#,
        )
        .unwrap();
        // 양성 대조(INV-10): 루트·직계 신원 태그가 모두 맞으면 재사용한다.
        assert!(is_valid_nts_staged_xml(&prec, "PrecService", "판례정보일련번호", "101"));
        // 음성 대조: 다른 사건의 본문(일련번호 불일치)·루트 불일치는 재사용하면 안 된다.
        assert!(!is_valid_nts_staged_xml(&prec, "PrecService", "판례정보일련번호", "102"));
        assert!(!is_valid_nts_staged_xml(&prec, "CgmExpcService", "판례정보일련번호", "101"));
        // 신원 태그가 없거나 비었거나 중첩 요소 안에 있으면 인정하지 않는다.
        for (name, body) in [
            ("missing.xml", "<PrecService><사건명>A</사건명></PrecService>"),
            ("empty.xml", "<PrecService><판례정보일련번호></판례정보일련번호><사건명>A</사건명></PrecService>"),
            ("self.xml", "<PrecService><판례정보일련번호/><사건명>A</사건명></PrecService>"),
            ("nested.xml", "<PrecService><기본정보><판례정보일련번호>101</판례정보일련번호></기본정보></PrecService>"),
        ] {
            let p = dir.join(name);
            fs::write(&p, format!(r#"<?xml version="1.0" encoding="UTF-8"?>{} "#, body)).unwrap();
            assert!(
                !is_valid_nts_staged_xml(&p, "PrecService", "판례정보일련번호", "101"),
                "{name} must not be accepted as serial 101"
            );
        }
        // 법령해석(CgmExpcService)은 법령해석일련번호로 대조한다.
        let cgm = dir.join("620001.xml");
        fs::write(
            &cgm,
            r#"<?xml version="1.0" encoding="UTF-8"?><CgmExpcService><법령해석일련번호>620001</법령해석일련번호><안건명><![CDATA[A]]></안건명></CgmExpcService>"#,
        )
        .unwrap();
        assert!(is_valid_nts_staged_xml(&cgm, "CgmExpcService", "법령해석일련번호", "620001"));
        assert!(!is_valid_nts_staged_xml(&cgm, "CgmExpcService", "법령해석일련번호", "620002"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_valid_nts_staged_xml_boundary_identity_forms() {
        let dir = std::env::temp_dir().join(format!("klaw_14_staged_boundary_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, body: &str| {
            let p = dir.join(name);
            fs::write(&p, body).unwrap();
            p
        };

        // [P3] 신원 태그 앞뒤 공백은 다듬어 대조하고, 요청 serial 쪽 공백에도 같은 규칙을 쓴다.
        let padded = write(
            "padded.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><판례정보일련번호>\n 101 \n</판례정보일련번호><사건명><![CDATA[A]]></사건명></PrecService>",
        );
        assert!(is_valid_nts_staged_xml(&padded, "PrecService", "판례정보일련번호", "101"));
        assert!(is_valid_nts_staged_xml(&padded, "PrecService", "판례정보일련번호", " 101 "));
        assert!(!is_valid_nts_staged_xml(&padded, "PrecService", "판례정보일련번호", "102"));

        // [P4] CDATA·문자 참조로 적힌 신원 값도 풀어서 대조하고, 다른 값이면 거부한다.
        let cdata = write(
            "cdata.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><판례정보일련번호><![CDATA[101]]></판례정보일련번호><사건명><![CDATA[A]]></사건명></PrecService>",
        );
        assert!(is_valid_nts_staged_xml(&cdata, "PrecService", "판례정보일련번호", "101"));
        assert!(!is_valid_nts_staged_xml(&cdata, "PrecService", "판례정보일련번호", "102"));
        let charref = write(
            "charref.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><판례정보일련번호>&#49;01</판례정보일련번호><사건명><![CDATA[A]]></사건명></PrecService>",
        );
        assert!(is_valid_nts_staged_xml(&charref, "PrecService", "판례정보일련번호", "101"));
        let badref = write(
            "badref.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><판례정보일련번호>&bogus;</판례정보일련번호><사건명><![CDATA[A]]></사건명></PrecService>",
        );
        assert!(!is_valid_nts_staged_xml(&badref, "PrecService", "판례정보일련번호", "101"));

        // [P5] UTF-8 BOM 이 붙은 파일도 같은 판정을 받는다.
        let bom_body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><판례정보일련번호>101</판례정보일련번호><사건명><![CDATA[A]]></사건명></PrecService>";
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(bom_body.as_bytes());
        let bom_path = dir.join("bom.xml");
        fs::write(&bom_path, &bom).unwrap();
        assert!(is_valid_nts_staged_xml(&bom_path, "PrecService", "판례정보일련번호", "101"));
        let mut bom_wrong = vec![0xEF, 0xBB, 0xBF];
        bom_wrong.extend_from_slice(bom_body.replace(">101<", ">102<").as_bytes());
        let bom_wrong_path = dir.join("bom_wrong.xml");
        fs::write(&bom_wrong_path, &bom_wrong).unwrap();
        assert!(!is_valid_nts_staged_xml(&bom_wrong_path, "PrecService", "판례정보일련번호", "101"));

        // [P6] 직계 신원 태그가 둘 이상이면 첫 값만 본다(vals[0] 규칙과 동일).
        let dup_wrong_first = write(
            "dup_wrong_first.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><판례정보일련번호>999</판례정보일련번호><판례정보일련번호>101</판례정보일련번호><사건명><![CDATA[A]]></사건명></PrecService>",
        );
        assert!(!is_valid_nts_staged_xml(&dup_wrong_first, "PrecService", "판례정보일련번호", "101"));
        let dup_right_first = write(
            "dup_right_first.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><판례정보일련번호>101</판례정보일련번호><판례정보일련번호>999</판례정보일련번호><사건명><![CDATA[A]]></사건명></PrecService>",
        );
        assert!(is_valid_nts_staged_xml(&dup_right_first, "PrecService", "판례정보일련번호", "101"));

        // [P1] 신원 태그가 일치해도 루트 이름이 다르면 거부한다.
        let wrong_root = write(
            "wrong_root.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><CgmExpcService><판례정보일련번호>101</판례정보일련번호><사건명><![CDATA[A]]></사건명></CgmExpcService>",
        );
        assert!(!is_valid_nts_staged_xml(&wrong_root, "PrecService", "판례정보일련번호", "101"));

        // [P7] 40바이트 미만 파일은 구조와 신원 태그가 온전해도 길이 하한에서 거부한다.
        let short = write("short.xml", "<P><S>1</S></P>");
        assert!(fs::metadata(&short).unwrap().len() < 40);
        assert!(!is_valid_nts_xml_bytes(b"<P><S>1</S></P>", "P"));
        assert!(!is_valid_nts_staged_xml(&short, "P", "S", "1"));

        // [P8] 파일이 없으면 거부한다(재수집).
        assert!(!is_valid_nts_staged_xml(
            &dir.join("absent.xml"),
            "PrecService",
            "판례정보일련번호",
            "101"
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_valid_nts_staged_xml_empty_and_nested_identity_guards() {
        let dir = std::env::temp_dir().join(format!(
            "klaw_14_staged_empty_nested_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, body: &str| {
            let p = dir.join(name);
            fs::write(&p, body).unwrap();
            p
        };

        // [P9] 빈 신원요소: 기대 serial 이 "" 이어도 빈 신원요소는 인정하지 않는다.
        // `is_valid_nts_staged_xml` 의 `!got.is_empty()` 가드를 고정한다.
        let empty = write(
            "empty.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><판례정보일련번호></판례정보일련번호><사건명>A</사건명></PrecService>",
        );
        assert!(fs::metadata(&empty).unwrap().len() >= 40);
        assert!(!is_valid_nts_staged_xml(
            &empty,
            "PrecService",
            "판례정보일련번호",
            ""
        ));
        let self_closed = write(
            "self.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><판례정보일련번호/><사건명>A</사건명></PrecService>",
        );
        assert!(fs::metadata(&self_closed).unwrap().len() >= 40);
        assert!(!is_valid_nts_staged_xml(
            &self_closed,
            "PrecService",
            "판례정보일련번호",
            ""
        ));
        // 양성 대조(INV-10): 빈 요소가 아닌 신원값은 그대로 인정한다.
        let ok = write(
            "ok.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><판례정보일련번호>101</판례정보일련번호><사건명>A</사건명></PrecService>",
        );
        assert!(is_valid_nts_staged_xml(
            &ok,
            "PrecService",
            "판례정보일련번호",
            "101"
        ));

        // [P10] 중첩 신원요소: 신원 태그가 신원 태그 안에 중첩되면 인정하지 않는다.
        // `root_direct_child_text` 의 `active && stack.len() >= 2` 깊이 가드를 고정한다.
        let nested_text_first = write(
            "nested_text_first.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><판례정보일련번호>101<판례정보일련번호>202</판례정보일련번호></판례정보일련번호><사건명>A</사건명></PrecService>",
        );
        assert!(fs::metadata(&nested_text_first).unwrap().len() >= 40);
        assert!(!is_valid_nts_staged_xml(
            &nested_text_first,
            "PrecService",
            "판례정보일련번호",
            "101"
        ));
        let nested_empty_inner = write(
            "nested_empty_inner.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><판례정보일련번호>101<판례정보일련번호/></판례정보일련번호><사건명>A</사건명></PrecService>",
        );
        assert!(fs::metadata(&nested_empty_inner).unwrap().len() >= 40);
        assert!(!is_valid_nts_staged_xml(
            &nested_empty_inner,
            "PrecService",
            "판례정보일련번호",
            "101"
        ));
        let nested_text_inner = write(
            "nested_text_inner.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><PrecService><판례정보일련번호><판례정보일련번호>101</판례정보일련번호></판례정보일련번호><사건명>A</사건명></PrecService>",
        );
        assert!(fs::metadata(&nested_text_inner).unwrap().len() >= 40);
        assert!(!is_valid_nts_staged_xml(
            &nested_text_inner,
            "PrecService",
            "판례정보일련번호",
            "101"
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_valid_nts_xml_bytes_entity_and_char_refs() {
        // 양성: 사전정의 엔티티와 유효한 문자 참조는 통과한다.
        let ok = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><a>1 &amp; 2 &lt; 3 &#65;&#x42;</a></PrecService>"#.as_bytes();
        assert!(is_valid_nts_xml_bytes(ok, "PrecService"));
        // 음성: 비-XML 문자 참조와 미정의 엔티티는 거부한다 (dom.rs 와 같은 판정).
        for bad_ref in ["&#1;", "&#xFFFE;", "&undefined;"] {
            let bad = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><a>x{bad_ref}y</a></PrecService>"#
            );
            assert!(
                !is_valid_nts_xml_bytes(bad.as_bytes(), "PrecService"),
                "{bad_ref} must be rejected"
            );
        }
    }

    #[test]
    fn load_prec_evt_map_skips_item_with_unresolvable_ref() {
        let dir = std::env::temp_dir().join(format!("klaw_ingest38_prec_evt_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // 양성 항목 1건 + 미정의 엔티티 항목 + 비-XML 문자 참조 항목.
        fs::write(
            dir.join("page_1.xml"),
            "<root>             <prec><판례일련번호>100</판례일련번호><사건종류명>A&amp;B</사건종류명><사건종류코드>1</사건종류코드></prec>             <prec><판례일련번호>200</판례일련번호><사건종류명>X&undefined;Y</사건종류명><사건종류코드>2</사건종류코드></prec>             <prec><판례일련번호>30&#1;0</판례일련번호><사건종류명>Z</사건종류명><사건종류코드>3</사건종류코드></prec>             </root>",
        )
        .unwrap();
        let map = load_prec_evt_map_from_list_dir(&dir);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(map.len(), 1, "only the resolvable item may enter the map: {map:?}");
        assert_eq!(map["100"].kind_name, "A&B");
        assert!(!map.contains_key("200"));
        assert!(!map.contains_key("300"));
    }


    fn prec_payload(dvo: Value) -> Value {
        json!({
            "status": "SUCCESS",
            "data": {
                "ASIQTB002PR01": {
                    "dcmDVO": dvo,
                    "dcmHwpEditorDVOList": [
                        {"dcmFleTy": "html", "dcmFleByte": "<p>타 사건 본문</p>"}
                    ]
                }
            }
        })
    }

    #[test]
    fn parse_prec_response_requires_matching_identity() {
        // Positive: 응답 신원이 요청 dcm_id 와 일치하면 OK.
        let ok = prec_payload(json!({
            "ntstDcmId": "990001",
            "ntstDcmTtl": "제목",
            "ntstDcmDscmCntn": "대법원-2025-두-1234",
            "ntstDcmRgtDt": "2025.05.10"
        }));
        let rec = parse_prec_response("1002", "990001".into(), &ok, None);
        assert_eq!(rec.status, STATUS_OK);
        assert!(rec.xml.contains("<판례정보일련번호>1002</판례정보일련번호>"));

        // Positive: 숫자형 신원과 선행 0 차이는 같은 식별자로 인정한다.
        for id_value in [json!(990001), json!("0990001"), json!(" 990001 ")] {
            let payload = prec_payload(json!({
                "ntstDcmId": id_value,
                "ntstDcmDscmCntn": "대법원-2025-두-1234"
            }));
            let rec = parse_prec_response("1002", "990001".into(), &payload, None);
            assert_eq!(rec.status, STATUS_OK, "identity {id_value} must match");
        }

        // Negative: 본문이 비어도 신원 불일치가 EMPTY 로 가려지지 않는다.
        let empty_other = json!({
            "status": "SUCCESS",
            "data": {"ASIQTB002PR01": {"dcmDVO": {"ntstDcmId": "990002"}}}
        });
        let rec = parse_prec_response("1002", "990001".into(), &empty_other, None);
        assert_eq!(rec.status, STATUS_IDENTITY_MISMATCH);
        assert_eq!(
            rec.msg,
            "nts identity mismatch: expected ntstDcmId 990001, got 990002"
        );
        assert!(rec.xml.is_empty());

        // Negative: dcmDVO 부재 + 본문 존재여도 OK 아님, XML 생성 금지 (#14).
        let no_dvo = json!({
            "status": "SUCCESS",
            "data": {"ASIQTB002PR01": {
                "dcmHwpEditorDVOList": [{"dcmFleTy": "html", "dcmFleByte": "<p>본문</p>"}]
            }}
        });
        let rec = parse_prec_response("1002", "990001".into(), &no_dvo, None);
        assert_eq!(rec.status, STATUS_IDENTITY_MISMATCH, "missing identity must not be OK");
        assert_eq!(
            rec.msg,
            "nts identity mismatch: expected ntstDcmId 990001, got missing"
        );
        assert!(rec.xml.is_empty(), "missing identity must not produce XML");

        // Negative: 다른 사건 신원 + 본문이면 OK 아님.
        let other = prec_payload(json!({
            "ntstDcmId": "990002",
            "ntstDcmTtl": "타 사건",
            "ntstDcmDscmCntn": "대법원-2025-두-9999",
            "ntstDcmRgtDt": "2025.05.10"
        }));
        let rec = parse_prec_response("1002", "990001".into(), &other, None);
        assert_eq!(rec.status, STATUS_IDENTITY_MISMATCH, "mismatched identity must not be OK");
        assert!(rec.xml.is_empty());

        // Negative: 신원 필드가 빈 문자열/비숫자면 OK 아님.
        for bad_id in [json!(""), json!("  "), json!("990001x"), json!(null), json!(true)] {
            let payload = prec_payload(json!({
                "ntstDcmId": bad_id,
                "ntstDcmDscmCntn": "대법원-2025-두-1234"
            }));
            let rec = parse_prec_response("1002", "990001".into(), &payload, None);
            assert_eq!(rec.status, STATUS_IDENTITY_MISMATCH, "bad identity {bad_id} must not be OK");
            assert!(rec.xml.is_empty());
        }
    }

    #[test]
    fn parse_cgm_expc_response_requires_matching_identity() {
        let meta = CgmMeta {
            name: "카탈로그 제목".into(),
            kind: "질의-1".into(),
            eff: "20250510".into(),
            ..Default::default()
        };
        let body = json!([{"dcmFleTy": "html", "dcmFleByte": "<p>본문</p>"}]);
        // Negative: dcmDVO 부재여도 카탈로그 메타+본문으로 OK 되면 안 된다 (#14).
        let no_dvo = json!({
            "status": "SUCCESS",
            "data": {"ASIQTB002PR01": {"dcmHwpEditorDVOList": body}}
        });
        let rec = parse_cgm_expc_response("2001", "010000000000053861".into(), &no_dvo, &meta);
        assert_eq!(rec.status, STATUS_IDENTITY_MISMATCH, "missing identity must not be OK");
        assert!(rec.xml.is_empty());

        // Negative: 다른 사건 신원.
        let other = json!({
            "status": "SUCCESS",
            "data": {"ASIQTB002PR01": {
                "dcmDVO": {"ntstDcmId": "010000000000053862", "ntstDcmGistCntn": "질의"},
                "dcmHwpEditorDVOList": body
            }}
        });
        let rec = parse_cgm_expc_response("2001", "010000000000053861".into(), &other, &meta);
        assert_eq!(rec.status, STATUS_IDENTITY_MISMATCH, "mismatched identity must not be OK");
        assert!(rec.xml.is_empty());
    }

    #[test]
    fn build_prec_xml_does_not_fabricate_court_code() {
        let base = PrecRecord {
            serial: "1".into(),
            status: STATUS_OK.into(),
            msg: String::new(),
            ntst_dcm_id: "990001".into(),
            title: "제목".into(),
            case_no: String::new(),
            date: "20250101".into(),
            court: String::new(),
            r#type: String::new(),
            evt_kind: String::new(),
            evt_kind_code: String::new(),
            gist: String::new(),
            refs: String::new(),
            ref_precs: String::new(),
            content: "본문".into(),
            xml: String::new(),
        };
        // Negative: 법원 미상/헌법재판소를 하급심 코드로 지어내지 않는다.
        for court in ["", "헌법재판소"] {
            let rec = PrecRecord { court: court.into(), ..base.clone() };
            let xml = build_prec_xml(&rec);
            assert!(!xml.contains("400202"), "court {court:?} must not fabricate 400202: {xml}");
            assert!(!xml.contains("400201"), "court {court:?} must not fabricate 400201: {xml}");
        }
        // Positive: 하급심 법원은 400202, 대법원은 400201.
        let lower = PrecRecord { court: "서울고등법원".into(), ..base.clone() };
        assert!(build_prec_xml(&lower).contains("<법원종류코드>400202</법원종류코드>"));
        let supreme = PrecRecord { court: "대법원".into(), ..base };
        assert!(build_prec_xml(&supreme).contains("<법원종류코드>400201</법원종류코드>"));
    }

    #[tokio::test]
    async fn resolve_dcm_id_errors_on_http_503_and_error_html_instead_of_none() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn spawn_once(raw_response: &'static str) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let _ = sock.write_all(raw_response.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            });
            format!("http://{addr}/LSW/precInfoP.do")
        }

        let client = make_nts_client().unwrap();
        let limiter = RateLimiter::new(1000.0);

        let url_503 = spawn_once(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 19\r\nConnection: close\r\n\r\nService Unavailable",
        )
        .await;
        assert!(resolve_dcm_id(&client, &url_503, "100", &limiter).await.is_err());

        let url_err_html = spawn_once(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n<html><body>일시적인 오류가 발생했습니다.</body></html>",
        )
        .await;
        assert!(resolve_dcm_id(&client, &url_err_html, "100", &limiter).await.is_err());

        let url_normal_no_dcm = spawn_once(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n<html><body><div>대법원 판례 상세 본문</div></body></html>",
        )
        .await;
        assert_eq!(
            resolve_dcm_id(&client, &url_normal_no_dcm, "100", &limiter).await.unwrap(),
            None
        );

        let url_ok = spawn_once(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n<html><a href=\"https://taxlaw.nts.go.kr/qt/USEQTA002P.do?ntstDcmId=010000000000053861\">go</a></html>",
        )
        .await;
        assert_eq!(
            resolve_dcm_id(&client, &url_ok, "100", &limiter).await.unwrap().as_deref(),
            Some("010000000000053861")
        );
    }

    #[test]
    fn decode_body_reuses_utf8_and_keeps_bom_and_lossy_semantics() {
        assert_eq!(decode_body(encoding_rs::UTF_8, "제1조".as_bytes().to_vec()), "제1조");
        // UTF-8 유효 입력은 복사 없이 같은 버퍼를 재사용한다(포인터·용량 유지).
        let mut buf = Vec::with_capacity(4096);
        buf.extend_from_slice("제1조 본문".as_bytes());
        let (ptr, cap) = (buf.as_ptr(), buf.capacity());
        let decoded = decode_body(encoding_rs::UTF_8, buf);
        assert_eq!(decoded, "제1조 본문");
        assert_eq!(decoded.as_ptr(), ptr, "decode_body copied the UTF-8 buffer");
        assert_eq!(decoded.capacity(), cap);
        // UTF-8 BOM 은 종전 encoding_rs 디코딩처럼 제거된다.
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice("가".as_bytes());
        assert_eq!(decode_body(encoding_rs::UTF_8, bom), "가");
        // 깨진 바이트열은 대체 문자로 떨어진다.
        assert_eq!(decode_body(encoding_rs::UTF_8, vec![b'a', 0xFF, b'b']), "a\u{fffd}b");
        // EUC-KR 선언은 그대로 그 인코딩으로 읽는다.
        let (euc, _, _) = encoding_rs::EUC_KR.encode("가");
        assert_eq!(decode_body(encoding_rs::EUC_KR, euc.into_owned()), "가");
    }

    #[tokio::test]
    async fn read_capped_text_rejects_body_over_limit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        async fn spawn_body(body: &'static str) -> String {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                if let Ok((mut sock, _)) = listener.accept().await {
                    let mut buf = [0u8; 1024];
                    let _ = sock.read(&mut buf).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}"
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                }
            });
            format!("http://{addr}/action.do")
        }
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let u1 = spawn_body("{\"ok\":true}").await;
        let resp = client.get(&u1).send().await.unwrap();
        assert_eq!(read_capped_text_with_limit(resp, 100).await.unwrap(), "{\"ok\":true}");
        let u2 = spawn_body("{\"ok\":true,\"pad\":\"012345678901234567890123456789012345678901234567890123456789\"}").await;
        let resp = client.get(&u2).send().await.unwrap();
        let err = read_capped_text_with_limit(resp, 40).await.unwrap_err();
        assert!(err.to_string().contains("exceeds 40"), "{err}");
    }
}
