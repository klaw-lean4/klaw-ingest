use klaw_spec::bill_patch::{LegislativePatch, PartialAmendOp};
use klaw_spec::{CalendarDate, Conservation, ConservationError, DocUid, StreamHeader, UnitCoord};
use regex::Regex;
use std::io::Write;
use std::sync::OnceLock;
use thiserror::Error;

pub const BILL_PATCH_SCHEMA_ID: &str = "klaw.spec.v1.bill_patch";
pub const BILL_PATCH_PRODUCER: &str = "klaw-bills";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmendmentKind {
    Enact,
    FullAmend,
    PartialAmend,
}

#[derive(Debug, Error)]
pub enum PatcherError {
    #[error("conservation check failed: {0}")]
    Conservation(#[from] ConservationError),
    #[error(
        "vacuous bill_patch output (ok={ok}, failed={failed}, skipped={skipped}, patches={patches})"
    )]
    VacuousOutput {
        ok: u64,
        failed: u64,
        skipped: u64,
        patches: usize,
    },
    #[error("JSON serialization/deserialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("missing StreamHeader line in JSONL")]
    MissingHeader,
    #[error("row count mismatch: header expected {expected}, got {actual}")]
    RowCountMismatch { expected: u64, actual: u64 },
}

/// Classifies a bill as enactment, full amendment, or partial amendment.
pub fn classify_bill(bill_name: &str, body: &str) -> AmendmentKind {
    if bill_name.contains("전부개정") || body.contains("전부를 다음과 같이 개정한다") {
        AmendmentKind::FullAmend
    } else if bill_name.contains("일부개정") || body.contains("일부를 다음과 같이 개정한다") {
        AmendmentKind::PartialAmend
    } else {
        AmendmentKind::Enact
    }
}

fn coord_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(제\d+조(?:의\d+)?)(?:제(\d+)항)?(?:제(\d+)호)?(?:([가-힣])목)?$").unwrap()
    })
}

/// Parses a Korean statutory unit coordinate such as `제10조의2제1항제3호`.
pub fn parse_unit_coord(doc: &DocUid, expr: &str) -> Option<UnitCoord> {
    let cleaned: String = expr.chars().filter(|c| !c.is_whitespace()).collect();
    let caps = coord_re().captures(&cleaned)?;
    let art_code = caps.get(1)?.as_str().to_string();
    let para_no = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
    let item_code = caps.get(3).map(|m| m.as_str().to_string());
    let sub_code = caps.get(4).map(|m| m.as_str().to_string());
    Some(UnitCoord(doc.clone(), art_code, para_no, item_code, sub_code))
}

fn directive_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:[①-⑳]\s*|(?:\d+|[가-하])\.\s+|\(\d+\)\s*)").unwrap())
}

fn directive_prefix_len(s: &str) -> usize {
    directive_prefix_re().find(s).map_or(0, |m| m.end())
}

fn replace_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"^(제\d+조(?:의\d+)?(?:제\d+항)?(?:제\d+호)?(?:[가-힣]목)?)\s*중\s*["“]([^"”]+)["”](?:을|를)\s*["“]([^"”]+)["”](?:으로|로)\s*한다"#,
        )
        .unwrap()
    })
}

fn insert_head_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(제\d+조(?:의\d+)?(?:제\d+항)?(?:제\d+호)?(?:[가-힣]목)?)(?:을|를)\s*다음과\s*같이\s*신설한다",
        )
        .unwrap()
    })
}

fn insert_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(제\d+조(?:의\d+)?(?:제\d+항)?(?:제\d+호)?(?:[가-힣]목)?)(?:을|를)\s*다음과\s*같이\s*신설한다\.?\s*(.*)$",
        )
        .unwrap()
    })
}

fn delete_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(제\d+조(?:의\d+)?(?:제\d+항)?(?:제\d+호)?(?:[가-힣]목)?)(?:을|를)\s*삭제한다",
        )
        .unwrap()
    })
}

fn renumber_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(제\d+조(?:의\d+)?(?:제\d+항)?(?:제\d+호)?)(?:을|를)\s*(제\d+조(?:의\d+)?(?:제\d+항)?(?:제\d+호)?)(?:으로|로)\s*한다",
        )
        .unwrap()
    })
}

fn is_complete_directive_tail(tail: &str) -> bool {
    let t = tail.trim();
    t.is_empty() || t == "."
}

fn starts_with_directive(s: &str) -> bool {
    let stripped = &s[directive_prefix_len(s)..];
    for re in [replace_re(), insert_head_re(), delete_re(), renumber_re()] {
        if let Some(m) = re.find(stripped) {
            let after = &stripped[m.end()..];
            if after.is_empty()
                || after.starts_with('.')
                || after.chars().next().is_some_and(char::is_whitespace)
            {
                return true;
            }
        }
    }
    false
}

/// Structured cross-statute amendment block extracted from `부칙` (`다른 법률의 개정`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrossStatuteAmendment {
    pub addendum_article: String,
    pub target_statute: String,
    pub target_doc: DocUid,
    pub effective_date: CalendarDate,
    pub operations: Vec<PartialAmendOp>,
}

fn kor_date_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d{4})년\s*(\d{1,2})월\s*(\d{1,2})일").unwrap())
}

fn kor_sihaeng_date_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(\d{4})년\s*(\d{1,2})월\s*(\d{1,2})일\s*부터\s*시행").unwrap()
    })
}

fn addendum_article_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(제\d+조(?:의\d+)?)\s*\(([^)]+)\)").unwrap())
}

fn cross_statute_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(제\d+조(?:의\d+)?)\s*\(\s*다른\s*법(?:률|령)(?:의\s*개정|의\s*폐지|의\s*개정\s*및\s*폐지)?\s*\)")
            .unwrap()
    })
}

/// Target clause of a `다른 법률의 개정` block. Real bills and statutes write the amended
/// statute either quoted (`「전자정부법」 일부를 다음과 같이 개정한다.`) or, more commonly, unquoted
/// (`① 전자정부법 일부를 다음과 같이 개정한다.`), sometimes with a `법률 제N호` prefix.
/// Capture group 1 is the quoted name, group 2 the unquoted name (excluding quotes and sentence dots).
fn cross_statute_target_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"^(?:[①-⑳]\s*|(?:\d+|[가-하])\.\s+|\(\d+\)\s*)?(?:(?:법률|대통령령|총리령|[가-힣]+부령)\s*제\d+호\s*)?(?:「\s*([^」]+?)\s*」|([^「」"“”.]+?))\s*일부를\s*다음과\s*같이\s*개정한다\.?$"#,
        )
        .unwrap()
    })
}

/// Extracts the statute name captured by `cross_statute_target_re`.
fn cross_statute_target_name(caps: &regex::Captures<'_>) -> Option<String> {
    if let Some(m) = caps.get(1) {
        let s = strip_trailing_promulgation_paren(m.as_str().trim()).trim();
        return (!s.is_empty()).then(|| s.to_string());
    }
    let raw = caps.get(2)?.as_str().trim();
    if raw.is_empty() || raw.contains("폐지한다") || raw.contains("개정한다") {
        return None;
    }
    let s = strip_trailing_promulgation_paren(raw).trim();
    (!s.is_empty()).then(|| s.to_string())
}

fn is_addendum_start(line: &str) -> bool {
    // Narrow: a body sentence starting "부칙 제1조에 따라…" is not an addendum
    // heading. Only the bare heading, a promulgation bracket, a parenthesised
    // title, or "부칙 제N조(제목)" article form starts the addendum.
    if line == "부칙" || line == "부 칙" {
        return true;
    }
    for prefix in ["부칙 <", "부 칙 <", "부칙(", "부 칙("] {
        if line.starts_with(prefix) {
            return true;
        }
    }
    for prefix in ["부칙 ", "부 칙 "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            if addendum_article_re().is_match(rest.trim_start()) {
                return true;
            }
        }
    }
    false
}

fn strip_trailing_promulgation_paren(name: &str) -> &str {
    static PAREN_RE: OnceLock<Regex> = OnceLock::new();
    let re = PAREN_RE.get_or_init(|| {
        Regex::new(r"\s*\(\s*(?:법률|대통령령|총리령|[가-힣]+부령)\s*제\d+호\s*\)$").unwrap()
    });
    if let Some(m) = re.find(name) {
        name[..m.start()].trim_end()
    } else {
        name.trim_end()
    }
}

fn has_statute_suffix(name: &str, allow_gyujeong: bool) -> bool {
    let base = strip_trailing_promulgation_paren(name.trim());
    let suffixes: &[&str] = if allow_gyujeong {
        &["법률", "법", "령", "규칙", "조례", "규정"]
    } else {
        &["법률", "법", "령", "규칙", "조례"]
    };
    suffixes.iter().any(|suf| base.ends_with(suf))
}

fn is_non_statute_compound_before_attached_conj(base: &str) -> bool {
    [
        "방법", "기법", "요법", "화법", "문법", "항법", "요령", "발령", "수령", "연령",
    ]
    .iter()
    .any(|w| base.ends_with(w))
}

fn clean_unquoted_statute_name(raw: &str) -> Option<String> {
    static ERA_PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    static PROM_PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    static ALLOWED_CHARS_RE: OnceLock<Regex> = OnceLock::new();

    let era_re = ERA_PREFIX_RE.get_or_init(|| {
        Regex::new(r"^이\s*법\s*시행\s*(?:당시\s*)?(?:종전의|전의)\s+").unwrap()
    });
    let prom_re = PROM_PREFIX_RE.get_or_init(|| {
        Regex::new(r"^(?:법률|대통령령|총리령|[가-힣]+부령)\s*제\d+호\s+").unwrap()
    });
    let chars_re =
        ALLOWED_CHARS_RE.get_or_init(|| Regex::new(r"^[가-힣A-Za-z0-9ㆍ·\s()]+$").unwrap());

    let mut cur = raw.trim();
    if let Some(m) = era_re.find(cur) {
        cur = cur[m.end()..].trim();
    }
    if let Some(m) = prom_re.find(cur) {
        cur = cur[m.end()..].trim();
    }
    if let Some(m) = era_re.find(cur) {
        cur = cur[m.end()..].trim();
    }
    if cur.is_empty() || !chars_re.is_match(cur) {
        return None;
    }
    if !has_statute_suffix(cur, false) {
        return None;
    }
    let base = strip_trailing_promulgation_paren(cur).trim();
    if base.chars().count() < 2 {
        return None;
    }
    if matches!(
        base,
        "법"
            | "법률"
            | "법령"
            | "명령"
            | "규칙"
            | "조례"
            | "영"
            | "시행령"
            | "시행규칙"
            | "구 법"
            | "구 법률"
            | "구 법령"
            | "구 명령"
            | "구 규칙"
            | "구 조례"
            | "구 영"
            | "구 시행령"
            | "구 시행규칙"
            | "종전의 법"
            | "종전의 법률"
            | "종전의 법령"
            | "종전의 명령"
            | "종전의 규칙"
            | "종전의 조례"
            | "종전의 영"
            | "종전의 시행령"
            | "종전의 시행규칙"
    ) {
        return None;
    }
    for bad_prefix in [
        "이 ",
        "그 ",
        "같은 ",
        "해당 ",
        "관련 ",
        "다른 ",
        "모든 ",
        "각 ",
    ] {
        if base.starts_with(bad_prefix) {
            return None;
        }
    }
    Some(base.to_string())
}

/// Statute names of a whole-statute abolition line (`…은/는/을/를 폐지한다.`).
///
/// Validates full subject structure so body sentences such as
/// `「전자정부법」에 따른 「정보화위원회」는 폐지한다.` or `이 사업을 폐지한다.` are rejected,
/// while supporting `종전의`/`이 법 시행 전의`/`구` qualifiers, stripping trailing
/// `(법률 제N호)` promulgation annotations, and splitting both quoted and unquoted
/// (`및`, `,`, `ㆍ`, and attached `과`/`와`) multi-statute abolition lists without breaking
/// single titles containing `및`, `과`, or `ㆍ`.
fn cross_statute_abolish_names(line: &str) -> Vec<String> {
    static QUOTED_ITEM_RE: OnceLock<Regex> = OnceLock::new();
    static CONJ_PREFIX_RE: OnceLock<Regex> = OnceLock::new();
    static UNQUOTED_SEP_RE: OnceLock<Regex> = OnceLock::new();

    let quoted_item = QUOTED_ITEM_RE.get_or_init(|| {
        Regex::new(
            r"^(?:(?:법률|대통령령|총리령|[가-힣]+부령)\s*제\d+호\s*)?(?:(구)\s+|(?:이\s*법\s*시행\s*(?:당시\s*)?)?(?:종전의|전의)\s+)?(?:(?:법률|대통령령|총리령|[가-힣]+부령)\s*제\d+호\s*)?「\s*([^」]+?)\s*」(?:\s*\(\s*(?:법률|대통령령|총리령|[가-힣]+부령)\s*제\d+호\s*\))?",
        )
        .unwrap()
    });
    let conj_prefix = CONJ_PREFIX_RE
        .get_or_init(|| Regex::new(r"^(?:,\s*(?:및\s*)?|(?:및|과|와)\s+|[ㆍ·]\s*)").unwrap());
    let unquoted_sep = UNQUOTED_SEP_RE.get_or_init(|| {
        Regex::new(r"(?:\s*,\s*(?:및\s+)?|\s+및\s+|\s*(?:과|와)\s+|\s*[ㆍ·]\s*)").unwrap()
    });

    let trimmed = line.trim();
    let no_dot = trimmed.strip_suffix('.').unwrap_or(trimmed).trim_end();
    let Some(before_verb) = no_dot.strip_suffix("폐지한다") else {
        return Vec::new();
    };
    let after_marker = before_verb[directive_prefix_len(before_verb)..].trim();
    if after_marker.is_empty() {
        return Vec::new();
    }

    let subject = ["은", "는", "을", "를"]
        .iter()
        .find_map(|p| after_marker.strip_suffix(p))
        .unwrap_or(after_marker)
        .trim();
    if subject.is_empty() {
        return Vec::new();
    }

    if subject.contains('「') || subject.contains('」') {
        let mut names = Vec::new();
        let mut rem = subject;
        loop {
            let Some(caps) = quoted_item.captures(rem) else {
                return Vec::new();
            };
            let m = caps.get(0).unwrap();
            let clean_inner = strip_trailing_promulgation_paren(caps[2].trim()).trim();
            if clean_inner.is_empty() || !has_statute_suffix(clean_inner, true) {
                return Vec::new();
            }
            let normalized = if caps.get(1).is_some() && !clean_inner.starts_with("구 ") {
                format!("구 {clean_inner}")
            } else {
                clean_inner.to_string()
            };
            names.push(normalized);
            rem = rem[m.end()..].trim_start();
            if rem.is_empty() {
                return names;
            }
            let Some(sep) = conj_prefix.find(rem) else {
                return Vec::new();
            };
            rem = rem[sep.end()..].trim_start();
            if rem.is_empty() {
                return Vec::new();
            }
        }
    }

    for disqualifier in [
        "에 따른",
        "에 의한",
        "에 따라",
        "의 규정에",
        "에서 정한",
        "소속 ",
        "\"",
        "“",
        "”",
        "'",
    ] {
        if subject.contains(disqualifier) {
            return Vec::new();
        }
    }

    let mut names = Vec::new();
    let mut seg_start = 0usize;
    for sep in unquoted_sep.find_iter(subject) {
        let candidate = subject[seg_start..sep.start()].trim();
        let sep_str = sep.as_str().trim();
        let is_attached_gwa_wa =
            (sep_str == "과" || sep_str == "와") && !sep.as_str().starts_with(char::is_whitespace);
        if let Some(valid) = clean_unquoted_statute_name(candidate) {
            if is_attached_gwa_wa && is_non_statute_compound_before_attached_conj(&valid) {
                continue;
            }
            names.push(valid);
            seg_start = sep.end();
        }
    }
    let tail = subject[seg_start..].trim();
    match clean_unquoted_statute_name(tail) {
        Some(valid) => {
            names.push(valid);
            names
        }
        None => Vec::new(),
    }
}

fn is_transitional_line(line: &str) -> bool {
    line.contains("경과조치")
        || line.contains("적용례")
        || line.contains("이 법 시행 당시")
        || line.contains("종전의 규정")
        || line.contains("종전의 예")
        || line.contains("유효기간")
        || line.contains("효력을 잃는다")
        || line.contains("폐지한다")
}

fn parse_korean_date_from_re(re: &Regex, text: &str) -> Option<CalendarDate> {
    let caps = re.captures(text)?;
    let year: u16 = caps.get(1)?.as_str().parse().ok()?;
    let month: u8 = caps.get(2)?.as_str().parse().ok()?;
    let day: u8 = caps.get(3)?.as_str().parse().ok()?;
    CalendarDate::new(year, month, day).ok()
}

fn parse_korean_date(text: &str) -> Option<CalendarDate> {
    parse_korean_date_from_re(kor_sihaeng_date_re(), text)
        .or_else(|| parse_korean_date_from_re(kor_date_re(), text))
}

/// Placeholder identity for a cross-statute target before master-table lookup:
/// `raw_id` is the statute name under a `statute:` prefix and `mst` is `"0"`, so
/// downstream resolution must replace both before treating this as a real DocUid.
fn target_statute_doc(base_doc: &DocUid, statute_name: &str, eff_date: CalendarDate) -> DocUid {
    DocUid {
        corpus: base_doc.corpus,
        raw_id: format!("statute:{}", statute_name.trim()),
        mst: "0".to_string(),
        eff_date,
    }
}

/// Finds the earliest end offset of a valid `…개정한다.` or `…폐지한다.` clause at the start of
/// `trimmed` when followed by non-empty trailing content on the same line.
fn find_earliest_target_or_abolish_split(trimmed: &str) -> Option<usize> {
    let mut earliest: Option<usize> = None;
    for marker in ["개정한다.", "폐지한다."] {
        let mut search_from = 0usize;
        while let Some(rel_pos) = trimmed[search_from..].find(marker) {
            let end = search_from + rel_pos + marker.len();
            if !trimmed[end..].trim().is_empty()
                && (cross_statute_target_re().is_match(&trimmed[..end])
                    || !cross_statute_abolish_names(&trimmed[..end]).is_empty())
            {
                earliest = Some(earliest.map_or(end, |prev| prev.min(end)));
                break;
            }
            search_from = end;
        }
    }
    earliest
}

fn starts_with_compound_boundary(s: &str) -> bool {
    let trimmed = s.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    if starts_with_directive(trimmed)
        || is_addendum_start(trimmed)
        || cross_statute_header_re().is_match(trimmed)
        || find_earliest_target_or_abolish_split(trimmed).is_some()
    {
        return true;
    }
    cross_statute_target_re().is_match(trimmed)
        || !cross_statute_abolish_names(trimmed).is_empty()
}

/// Split same-line compounds so no segment is silently dropped:
/// header + target/abolition (earliest marker first) + multiple directives become individual lines.
fn expand_compound_lines(body: &str) -> Vec<String> {
    fn split_once(line: &str) -> Option<(String, String)> {
        let trimmed = line.trim();
        if let Some(caps) = cross_statute_header_re().captures(trimmed) {
            let m = caps.get(0).unwrap();
            let rest = trimmed[m.end()..].trim();
            if !rest.is_empty() {
                return Some((trimmed[..m.end()].to_string(), rest.to_string()));
            }
        }
        if let Some(end) = find_earliest_target_or_abolish_split(trimmed) {
            return Some((trimmed[..end].to_string(), trimmed[end..].trim().to_string()));
        }
        // Multiple directives on one line (including `1. … 2. …`, `① … ② …`, and
        // `…신설한다. …삭제한다.`): split after a directive terminator at the start
        // (after an optional item/paragraph prefix).
        let prefix_len = directive_prefix_len(trimmed);
        let stripped = &trimmed[prefix_len..];
        for re in [replace_re(), insert_head_re(), delete_re(), renumber_re()] {
            if let Some(m) = re.find(stripped) {
                debug_assert_eq!(m.start(), 0);
                let mut end = prefix_len + m.end();
                let after = &trimmed[end..];
                if after.starts_with('.') {
                    end += 1;
                } else if !after.chars().next().is_some_and(char::is_whitespace) {
                    continue;
                }
                let rest = trimmed[end..].trim();
                if !rest.is_empty() {
                    return Some((trimmed[..end].to_string(), rest.to_string()));
                }
            }
        }
        // Non-directive sentence followed on the same line (outside quotes) by a directive or
        // cross-statute header/target (e.g. `제5조(신고) …신고한다. 2. 제6조제1항을 삭제한다.`).
        let mut in_ascii_quote = false;
        let mut curly_depth = 0usize;
        let mut angle_depth = 0usize;
        for (byte_idx, ch) in trimmed.char_indices() {
            match ch {
                '"' => in_ascii_quote = !in_ascii_quote,
                '“' => curly_depth += 1,
                '”' => curly_depth = curly_depth.saturating_sub(1),
                '「' => angle_depth += 1,
                '」' => angle_depth = angle_depth.saturating_sub(1),
                '.' if byte_idx > 0 && !in_ascii_quote && curly_depth == 0 && angle_depth == 0 => {
                    let head_end = byte_idx + 1;
                    let tail = trimmed[head_end..].trim_start();
                    if !tail.is_empty() && starts_with_compound_boundary(tail) {
                        return Some((trimmed[..head_end].trim().to_string(), tail.to_string()));
                    }
                }
                _ => {}
            }
        }
        None
    }

    let mut out = Vec::new();
    for line in body.lines() {
        let mut rest = line.trim().to_string();
        // `부칙 제1조(시행일) …` / `부 칙 제1조(시행일) …`: split the addendum heading from the
        // article so both the addendum start and the article header are processed.
        for prefix in ["부칙 ", "부 칙 "] {
            if let Some(tail) = rest.strip_prefix(prefix) {
                let tail = tail.trim_start();
                if addendum_article_re().is_match(tail) {
                    out.push(prefix.trim().to_string());
                    rest = tail.to_string();
                    break;
                }
            }
        }
        while let Some((head, tail)) = split_once(&rest) {
            out.push(head);
            rest = tail;
        }
        out.push(rest);
    }
    out
}

/// Extracts the primary effective date from a `시행일` clause while skipping `다만` provisos
/// whether they appear as a separate sentence or as a leading comma-joined clause
/// (`다만, 제5조는 …부터 시행하고, 이 법은 …부터 시행한다.`).
fn extract_main_effective_date(text: &str, require_sihaeng_verb: bool) -> Option<CalendarDate> {
    static PROVISO_MAIN_RESUME_RE: OnceLock<Regex> = OnceLock::new();
    let resume_re = PROVISO_MAIN_RESUME_RE.get_or_init(|| {
        Regex::new(
            r"(?:하고|하며|하되|하나),?\s*(이\s*(?:법률|법령|법|영|대통령령|총리령|부령|조례|규칙)(?:은|는)\s*.*)$",
        )
        .unwrap()
    });

    for raw_sent in text.split('.') {
        let trimmed = raw_sent.trim();
        if trimmed.is_empty() {
            continue;
        }
        let sent = trimmed[directive_prefix_len(trimmed)..].trim();
        if sent.is_empty() {
            continue;
        }
        let main_clause = if sent.starts_with("다만") {
            let Some(caps) = resume_re.captures(sent) else {
                continue;
            };
            caps.get(1).unwrap().as_str().trim()
        } else {
            sent.split("다만").next().unwrap_or(sent).trim()
        };
        if main_clause.is_empty() {
            continue;
        }
        if require_sihaeng_verb
            && (!main_clause.contains("부터 시행") || main_clause.contains("유효기간"))
        {
            continue;
        }
        if let Some(d) = parse_korean_date(main_clause) {
            return Some(d);
        }
    }
    None
}

/// The addendum's default effective date comes only from its 시행일 article
/// (or an unnumbered "…부터 시행한다" line), never from 유효기간/경과조치/
/// 적용례 articles or `다만` provisos (INV-02/INV-05/INV-06).
fn addendum_effective_date(lines: &[&str], default: CalendarDate) -> CalendarDate {
    let mut in_addendum = false;
    let mut in_article = false;
    let mut in_effective_article = false;
    for raw in lines {
        let line = raw.trim();
        if is_addendum_start(line) {
            in_addendum = true;
            in_article = false;
            in_effective_article = false;
            continue;
        }
        if !in_addendum {
            continue;
        }
        if let Some(caps) = addendum_article_re().captures(line) {
            in_article = true;
            in_effective_article = caps[2].contains("시행일");
            if in_effective_article {
                let after_header = &line[caps.get(0).unwrap().end()..];
                if let Some(d) = extract_main_effective_date(after_header, false) {
                    return d;
                }
            }
            continue;
        }
        if in_effective_article {
            if let Some(d) = extract_main_effective_date(line, false) {
                return d;
            }
        } else if !in_article {
            // Only an unnumbered effective-date sentence outside any article may set the
            // addendum date; dates inside 경과조치/적용례 articles are their own dates.
            if let Some(d) = extract_main_effective_date(line, true) {
                return d;
            }
        }
    }
    default
}

/// Titles of the bill's own `부칙` provisions. Only these (plus next-addendum-article numbers)
/// end an inserted-unit body inside a cross-statute block; inserted article headings such as
/// `다른 법률과의 관계` or `신고` do not.
fn is_addendum_provision_title(title: &str) -> bool {
    ["시행일", "경과조치", "적용례", "유효기간", "재검토"]
        .iter()
        .any(|k| title.contains(k))
        || [
            "다른 법률의 개정",
            "다른 법률의 폐지",
            "다른 법령의 개정",
            "다른 법령의 폐지",
        ]
        .iter()
        .any(|k| title.contains(k))
}

/// Candidate numbers for the bill's next `부칙` article:
/// - `제2조` → `["제3조", "제2조의2"]`
/// - `제2조의2` → `["제3조", "제2조의3"]`
fn next_addendum_articles(article: &str) -> Vec<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^제(\d+)조(?:의(\d+))?$").unwrap());
    let Some(caps) = re.captures(article.trim()) else {
        return Vec::new();
    };
    let Ok(base) = caps[1].parse::<u32>() else {
        return Vec::new();
    };
    let mut out = vec![format!("제{}조", base + 1)];
    if let Some(sub) = caps.get(2) {
        if let Ok(sub_n) = sub.as_str().parse::<u32>() {
            out.push(format!("제{}조의{}", base, sub_n + 1));
        }
    } else {
        out.push(format!("제{}조의2", base));
    }
    out
}

/// Parses a single partial-amendment directive at `lines[idx]`, returning the op and next index.
fn parse_directive_at(
    doc: &DocUid,
    lines: &[&str],
    idx: usize,
    in_addendum: bool,
    next_addendum_articles: &[String],
) -> Option<(PartialAmendOp, usize)> {
    let raw_line = lines[idx].trim();
    let line = &raw_line[directive_prefix_len(raw_line)..];

    if let Some(caps) = replace_re().captures(line) {
        let m = caps.get(0).unwrap();
        if is_complete_directive_tail(&line[m.end()..]) {
            let target = parse_unit_coord(doc, &caps[1])?;
            return Some((
                PartialAmendOp::ReplaceSpan {
                    target,
                    old_span: caps[2].to_string(),
                    new_span: caps[3].to_string(),
                },
                idx + 1,
            ));
        }
    }

    if let Some(caps) = insert_re().captures(line) {
        let target = parse_unit_coord(doc, &caps[1])?;
        let target_is_whole_article =
            target.2.is_none() && target.3.is_none() && target.4.is_none();
        let inline_text = caps[2].trim();
        let mut seen_own_heading = false;
        let mut inserted = if !inline_text.is_empty() {
            if target_is_whole_article
                && addendum_article_re()
                    .captures(inline_text)
                    .is_some_and(|c| c[1].trim() == target.1)
            {
                seen_own_heading = true;
            }
            inline_text.to_string()
        } else {
            String::new()
        };
        // Collect subsequent body lines until next directive/blank/addendum/header
        let mut next_idx = idx + 1;
        while next_idx < lines.len() {
            let next_trimmed = lines[next_idx].trim();
            let mut is_own_heading = false;
            let heading_boundary = in_addendum
                && addendum_article_re().captures(next_trimmed).is_some_and(|caps| {
                    let article = caps[1].trim();
                    let title = caps[2].trim();
                    let collides_with_next_addendum =
                        next_addendum_articles.iter().any(|a| a == article);
                    if target_is_whole_article
                        && !seen_own_heading
                        && inserted.is_empty()
                        && article == target.1
                        && (!collides_with_next_addendum || !is_addendum_provision_title(title))
                    {
                        // Non-colliding own headings (`제5조(적용례)` inside 부칙 제2조) are kept
                        // regardless of title keywords; colliding numbers (`제3조` inside 부칙
                        // 제2조) keep `제3조(신고)` once while terminating on `제3조(경과조치)`.
                        is_own_heading = true;
                        return false;
                    }
                    collides_with_next_addendum || is_addendum_provision_title(title)
                });
            if next_trimmed.is_empty()
                || is_addendum_start(next_trimmed)
                || heading_boundary
                || cross_statute_header_re().is_match(next_trimmed)
                || cross_statute_target_re().is_match(next_trimmed)
                || !cross_statute_abolish_names(next_trimmed).is_empty()
                || starts_with_directive(next_trimmed)
            {
                break;
            }
            if is_own_heading {
                seen_own_heading = true;
            }
            if !inserted.is_empty() {
                inserted.push('\n');
            }
            inserted.push_str(next_trimmed);
            next_idx += 1;
        }
        return Some((
            PartialAmendOp::InsertUnit {
                target,
                text: inserted,
            },
            next_idx,
        ));
    }

    if let Some(caps) = delete_re().captures(line) {
        let m = caps.get(0).unwrap();
        if is_complete_directive_tail(&line[m.end()..]) {
            let target = parse_unit_coord(doc, &caps[1])?;
            return Some((PartialAmendOp::DeleteUnit { target }, idx + 1));
        }
    }

    if let Some(caps) = renumber_re().captures(line) {
        let m = caps.get(0).unwrap();
        if is_complete_directive_tail(&line[m.end()..]) {
            let from = parse_unit_coord(doc, &caps[1])?;
            let to = parse_unit_coord(doc, &caps[2])?;
            return Some((PartialAmendOp::RenumberUnit { from, to }, idx + 1));
        }
    }

    None
}

/// Parses `부칙` cross-statute amendment blocks (`제N조(다른 법률의 개정)`).
pub fn parse_addendum_cross_statute_amendments(
    doc: &DocUid,
    body: &str,
    default_effective_date: CalendarDate,
) -> Vec<CrossStatuteAmendment> {
    let mut results: Vec<CrossStatuteAmendment> = Vec::new();
    let owned = expand_compound_lines(body);
    let lines: Vec<&str> = owned.iter().map(String::as_str).collect();
    let mut idx = 0;
    let mut in_addendum = false;
    let addendum_eff_date = addendum_effective_date(&lines, default_effective_date);
    let mut current_addendum_article: Option<String> = None;
    let mut current_block: Option<CrossStatuteAmendment> = None;

    let flush = |block: &mut Option<CrossStatuteAmendment>,
                 out: &mut Vec<CrossStatuteAmendment>| {
        if let Some(b) = block.take() {
            if !b.operations.is_empty() {
                out.push(b);
            }
        }
    };

    while idx < lines.len() {
        let line = lines[idx].trim();
        if line.is_empty() {
            idx += 1;
            continue;
        }

        if is_addendum_start(line) {
            flush(&mut current_block, &mut results);
            in_addendum = true;
            current_addendum_article = None;
            idx += 1;
            continue;
        }

        if !in_addendum {
            idx += 1;
            continue;
        }

        if let Some(caps) = cross_statute_header_re().captures(line) {
            flush(&mut current_block, &mut results);
            current_addendum_article = Some(caps[1].to_string());
            idx += 1;
            continue;
        }

        if addendum_article_re().is_match(line) {
            flush(&mut current_block, &mut results);
            current_addendum_article = None;
            idx += 1;
            continue;
        }

        if current_addendum_article.is_none() {
            idx += 1;
            continue;
        }

        if let Some(caps) = cross_statute_target_re().captures(line) {
            if let Some(statute_name) = cross_statute_target_name(&caps) {
                flush(&mut current_block, &mut results);
                let target_doc = target_statute_doc(doc, &statute_name, addendum_eff_date);
                current_block = Some(CrossStatuteAmendment {
                    addendum_article: current_addendum_article.clone().unwrap_or_default(),
                    target_statute: statute_name,
                    target_doc,
                    effective_date: addendum_eff_date,
                    operations: Vec::new(),
                });
            }
            idx += 1;
            continue;
        }

        let abolish_names = cross_statute_abolish_names(line);
        if !abolish_names.is_empty() {
            // klaw.spec.v1.bill_patch has no abolition variant yet (spec RFC
            // territory); preserve each statute explicitly instead of dropping it.
            flush(&mut current_block, &mut results);
            for statute_name in abolish_names {
                let target_doc = target_statute_doc(doc, &statute_name, addendum_eff_date);
                let target = UnitCoord(target_doc.clone(), "부칙".to_string(), None, None, None);
                results.push(CrossStatuteAmendment {
                    addendum_article: current_addendum_article.clone().unwrap_or_default(),
                    target_statute: statute_name,
                    target_doc,
                    effective_date: addendum_eff_date,
                    operations: vec![PartialAmendOp::TransitionalCondition {
                        target,
                        condition_text: line.to_string(),
                        effective_from: Some(addendum_eff_date),
                    }],
                });
            }
            idx += 1;
            continue;
        }

        let next_articles = current_addendum_article
            .as_deref()
            .map(next_addendum_articles)
            .unwrap_or_default();
        if let Some(block) = current_block.as_mut() {
            if let Some((op, next_idx)) =
                parse_directive_at(&block.target_doc, &lines, idx, true, &next_articles)
            {
                block.operations.push(op);
                idx = next_idx;
                continue;
            }
        }

        idx += 1;
    }

    flush(&mut current_block, &mut results);
    results
}

/// Converts parsed `부칙` cross-statute amendments into `klaw.spec.v1.bill_patch` entries.
pub fn build_cross_statute_patches(
    doc: &DocUid,
    body: &str,
    default_effective_date: CalendarDate,
) -> Vec<LegislativePatch> {
    parse_addendum_cross_statute_amendments(doc, body, default_effective_date)
        .into_iter()
        .map(|entry| LegislativePatch::PartialAmendOp {
            doc: entry.target_doc,
            effective_date: entry.effective_date,
            operations: entry.operations,
        })
        .collect()
}

/// Parses partial-amendment directives and `부칙` transitional clauses from bill body text.
pub fn parse_partial_amend_ops(
    doc: &DocUid,
    body: &str,
    default_effective_date: CalendarDate,
) -> Vec<PartialAmendOp> {
    let mut ops = Vec::new();
    let owned = expand_compound_lines(body);
    let lines: Vec<&str> = owned.iter().map(String::as_str).collect();
    let mut idx = 0;
    let mut in_addendum = false;
    let mut cross_addendum_article: Option<String> = None;
    let mut in_cross_target = false;
    let addendum_eff_date: Option<CalendarDate> =
        Some(addendum_effective_date(&lines, default_effective_date));

    while idx < lines.len() {
        let line = lines[idx].trim();
        if line.is_empty() {
            idx += 1;
            continue;
        }

        if is_addendum_start(line) {
            in_addendum = true;
            cross_addendum_article = None;
            in_cross_target = false;
            idx += 1;
            continue;
        }

        if in_addendum {
            if let Some(caps) = cross_statute_header_re().captures(line) {
                cross_addendum_article = Some(caps[1].to_string());
                in_cross_target = false;
                idx += 1;
                continue;
            }
            if addendum_article_re().is_match(line) {
                cross_addendum_article = None;
                in_cross_target = false;
            }
            if let Some(ref cross_art) = cross_addendum_article {
                if cross_statute_target_re().is_match(line) {
                    in_cross_target = true;
                    idx += 1;
                    continue;
                }
                if !cross_statute_abolish_names(line).is_empty() {
                    in_cross_target = false;
                    idx += 1;
                    continue;
                }
                if in_cross_target {
                    let next_articles = next_addendum_articles(cross_art);
                    if let Some((_, next_idx)) =
                        parse_directive_at(doc, &lines, idx, true, &next_articles)
                    {
                        idx = next_idx;
                        continue;
                    }
                }
                idx += 1;
                continue;
            }
            if cross_statute_target_re().is_match(line) {
                idx += 1;
                continue;
            }
            if is_transitional_line(line) {
                // effective_from is the addendum 시행일; dates inside the
                // condition text (expiry, 기준일) are not effective-from.
                let effective_from = addendum_eff_date;
                let target = UnitCoord(doc.clone(), "부칙".to_string(), None, None, None);
                ops.push(PartialAmendOp::TransitionalCondition {
                    target,
                    condition_text: line.to_string(),
                    effective_from,
                });
            }
            idx += 1;
            continue;
        }

        if let Some((op, next_idx)) = parse_directive_at(doc, &lines, idx, false, &[]) {
            ops.push(op);
            idx = next_idx;
            continue;
        }

        idx += 1;
    }

    ops
}

/// Builds a `klaw_spec::LegislativePatch` from bill metadata and body text.
pub fn build_legislative_patch(
    doc: DocUid,
    bill_name: &str,
    body: &str,
    effective_date: CalendarDate,
) -> LegislativePatch {
    match classify_bill(bill_name, body) {
        AmendmentKind::Enact => LegislativePatch::EnactLaw {
            doc,
            title: bill_name.to_string(),
            effective_date,
        },
        AmendmentKind::FullAmend => LegislativePatch::FullAmendLaw {
            doc,
            title: bill_name.to_string(),
            effective_date,
        },
        AmendmentKind::PartialAmend => {
            let operations = parse_partial_amend_ops(&doc, body, effective_date);
            LegislativePatch::PartialAmendOp {
                doc,
                effective_date,
                operations,
            }
        }
    }
}

/// Builds the primary `LegislativePatch` plus any `부칙` cross-statute patches.
pub fn build_all_legislative_patches(
    doc: DocUid,
    bill_name: &str,
    body: &str,
    effective_date: CalendarDate,
) -> Vec<LegislativePatch> {
    let mut patches = vec![build_legislative_patch(
        doc.clone(),
        bill_name,
        body,
        effective_date,
    )];
    patches.extend(build_cross_statute_patches(&doc, body, effective_date));
    patches
}

/// Returns true when a `LegislativePatch` carries a non-empty legislative payload.
pub fn patch_has_effective_change(patch: &LegislativePatch) -> bool {
    match patch {
        LegislativePatch::EnactLaw { title, .. } | LegislativePatch::FullAmendLaw { title, .. } => {
            !title.trim().is_empty()
        }
        LegislativePatch::PartialAmendOp { operations, .. } => !operations.is_empty(),
    }
}

/// Parses a single bill text input and accounts `Conservation` (`input = 1`) honestly:
/// - whitespace-only / empty `body` → `skipped = 1`
/// - non-empty `body` producing zero effective patch payloads → `failed = 1`
/// - non-empty `body` producing at least one effective patch payload → `ok = 1`
pub fn parse_bill_fixture_with_conservation(
    doc: DocUid,
    bill_name: &str,
    body: &str,
    effective_date: CalendarDate,
) -> (Vec<LegislativePatch>, Conservation) {
    if body.trim().is_empty() {
        return (
            Vec::new(),
            Conservation {
                input: 1,
                ok: 0,
                failed: 0,
                skipped: 1,
            },
        );
    }
    let patches = build_all_legislative_patches(doc, bill_name, body, effective_date);
    if patches.iter().any(patch_has_effective_change) {
        (
            patches,
            Conservation {
                input: 1,
                ok: 1,
                failed: 0,
                skipped: 0,
            },
        )
    } else {
        (
            Vec::new(),
            Conservation {
                input: 1,
                ok: 0,
                failed: 1,
                skipped: 0,
            },
        )
    }
}

/// Writes a deterministic `klaw.spec.v1.bill_patch` JSONL stream after validating `Conservation`
/// and refusing vacuous (`ok == 0` or zero effective payload) output (INV-03).
pub fn write_bill_patch_jsonl<W: Write>(
    writer: &mut W,
    patches: &[LegislativePatch],
    conservation: Conservation,
) -> Result<(), PatcherError> {
    conservation.validate()?;
    if patches.is_empty()
        || conservation.ok == 0
        || !patches.iter().any(patch_has_effective_change)
    {
        return Err(PatcherError::VacuousOutput {
            ok: conservation.ok,
            failed: conservation.failed,
            skipped: conservation.skipped,
            patches: patches.len(),
        });
    }
    let header = StreamHeader {
        schema_id: BILL_PATCH_SCHEMA_ID.to_string(),
        producer: BILL_PATCH_PRODUCER.to_string(),
        expected_rows: patches.len() as u64,
    };
    serde_json::to_writer(&mut *writer, &header)?;
    writer.write_all(b"\n")?;
    for patch in patches {
        serde_json::to_writer(&mut *writer, patch)?;
        writer.write_all(b"\n")?;
    }
    Ok(())
}

/// Reads and validates a `klaw.spec.v1.bill_patch` JSONL stream.
pub fn read_bill_patch_jsonl(
    input: &str,
) -> Result<(StreamHeader, Vec<LegislativePatch>), PatcherError> {
    let mut lines = input.lines().filter(|l| !l.trim().is_empty());
    let header_line = lines.next().ok_or(PatcherError::MissingHeader)?;
    let header: StreamHeader = serde_json::from_str(header_line)?;
    let mut patches = Vec::new();
    for line in lines {
        patches.push(serde_json::from_str::<LegislativePatch>(line)?);
    }
    if patches.len() as u64 != header.expected_rows {
        return Err(PatcherError::RowCountMismatch {
            expected: header.expected_rows,
            actual: patches.len() as u64,
        });
    }
    Ok((header, patches))
}
