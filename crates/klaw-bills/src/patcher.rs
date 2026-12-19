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
    let para_no = caps
        .get(2)
        .and_then(|m| m.as_str().parse::<u32>().ok());
    let item_code = caps.get(3).map(|m| m.as_str().to_string());
    let sub_code = caps.get(4).map(|m| m.as_str().to_string());
    Some(UnitCoord(doc.clone(), art_code, para_no, item_code, sub_code))
}

fn replace_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(제\d+조(?:의\d+)?(?:제\d+항)?(?:제\d+호)?(?:[가-힣]목)?)\s*중\s*["“]([^"”]+)["”](?:을|를)\s*["“]([^"”]+)["”](?:으로|로)\s*한다"#,
        )
        .unwrap()
    })
}

fn insert_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(제\d+조(?:의\d+)?(?:제\d+항)?(?:제\d+호)?(?:[가-힣]목)?)(?:을|를)\s*다음과\s*같이\s*신설한다\.?\s*(.*)$",
        )
        .unwrap()
    })
}

fn delete_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(제\d+조(?:의\d+)?(?:제\d+항)?(?:제\d+호)?(?:[가-힣]목)?)(?:을|를)\s*삭제한다",
        )
        .unwrap()
    })
}

fn renumber_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(제\d+조(?:의\d+)?(?:제\d+항)?(?:제\d+호)?)(?:을|를)\s*(제\d+조(?:의\d+)?(?:제\d+항)?(?:제\d+호)?)(?:으로|로)\s*한다",
        )
        .unwrap()
    })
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

fn addendum_article_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(제\d+조(?:의\d+)?)\s*\(([^)]+)\)").unwrap())
}

fn cross_statute_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(제\d+조(?:의\d+)?)\s*\(\s*다른\s*법(?:률|령)(?:의\s*개정|의\s*폐지)?\s*\)")
            .unwrap()
    })
}

/// Target clause of a `다른 법률의 개정` block. Real bills and statutes write the amended
/// statute either quoted (`「전자정부법」 일부를 다음과 같이 개정한다.`) or, more commonly, unquoted
/// (`① 전자정부법 일부를 다음과 같이 개정한다.`), sometimes with a `법률 제N호` prefix.
/// Capture group 1 is the quoted name, group 2 the unquoted name.
fn cross_statute_target_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:[①-⑳]|\d+\.)?\s*(?:법률\s*제\d+호\s*)?(?:「\s*([^」]+?)\s*」|(.+?))\s*일부를\s*다음과\s*같이\s*개정한다\.?$",
        )
        .unwrap()
    })
}

/// Extracts the statute name captured by `cross_statute_target_re` or `cross_statute_abolish_re`.
fn cross_statute_target_name(caps: &regex::Captures<'_>) -> Option<String> {
    caps.get(1)
        .or_else(|| caps.get(2))
        .map(|m| m.as_str().trim().to_string())
        .filter(|s| !s.is_empty())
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

fn cross_statute_abolish_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:[①-⑳]|\d+\.)?\s*(?:법률\s*제\d+호\s*)?(?:「\s*([^」]+?)\s*」|([가-힣A-Za-z0-9ㆍ·,\s()]*?(?:법률|법|령|규칙|조례)))\s*(?:은|는|을|를)?\s*폐지한다\.?$",
        )
        .unwrap()
    })
}

/// Statute names of a whole-statute abolition line. Multiple quoted names
/// (`「A」 및 「B」은 폐지한다.`) each become their own entry; the unquoted form accepts only a
/// statute-name suffix so ordinary sentences ending in `폐지한다` are not captured.
fn cross_statute_abolish_names(line: &str) -> Vec<String> {
    static QUOTED: OnceLock<Regex> = OnceLock::new();
    let quoted = QUOTED.get_or_init(|| Regex::new(r"「\s*([^」]+?)\s*」").unwrap());
    let trimmed = line.trim_end();
    if !trimmed.ends_with("폐지한다.") && !trimmed.ends_with("폐지한다") {
        return Vec::new();
    }
    let names: Vec<String> = quoted
        .captures_iter(line)
        .map(|c| c[1].trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if !names.is_empty() {
        return names;
    }
    if let Some(caps) = cross_statute_abolish_re().captures(line) {
        if let Some(name) = cross_statute_target_name(&caps) {
            return vec![name];
        }
    }
    Vec::new()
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

fn parse_korean_date(text: &str) -> Option<CalendarDate> {
    let caps = kor_date_re().captures(text)?;
    let year: u16 = caps.get(1)?.as_str().parse().ok()?;
    let month: u8 = caps.get(2)?.as_str().parse().ok()?;
    let day: u8 = caps.get(3)?.as_str().parse().ok()?;
    CalendarDate::new(year, month, day).ok()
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


/// Split same-line compounds so no segment is silently dropped:
/// header + target + directive on one line becomes three lines.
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
        for marker in ["개정한다.", "폐지한다."] {
            if let Some(pos) = trimmed.find(marker) {
                let end = pos + marker.len();
                let rest = trimmed[end..].trim();
                if !rest.is_empty()
                    && (cross_statute_target_re().is_match(&trimmed[..end])
                        || !cross_statute_abolish_names(&trimmed[..end]).is_empty())
                {
                    return Some((trimmed[..end].to_string(), rest.to_string()));
                }
            }
        }
        // Multiple directives on one line: split after a directive terminator so the
        // second directive is not silently dropped.
        for re in [replace_re(), delete_re(), renumber_re()] {
            if let Some(m) = re.find(trimmed) {
                if m.start() == 0 {
                    let mut end = m.end();
                    if trimmed[end..].starts_with('.') {
                        end += 1;
                    }
                    let rest = trimmed[end..].trim();
                    if !rest.is_empty() {
                        return Some((trimmed[..end].to_string(), rest.to_string()));
                    }
                }
            }
        }
        None
    }
    let mut out = Vec::new();
    for line in body.lines() {
        let mut rest = line.trim().to_string();
        // `부칙 제1조(시행일) …` / `부 칙 제1조(시행일) …`: split the addendum heading from the
        // article so both the addendum start and the article header (시행일, 다른 법률의 개정,
        // …) are processed.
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

/// The addendum's default effective date comes only from its 시행일 article
/// (or an unnumbered "…부터 시행한다" line), never from 유효기간/경과조치/
/// 적용례 articles: an expiry date must not leak into later articles or into
/// cross-statute patches (INV-02/INV-06). Scanned up front so article order
/// (e.g. 유효기간 before 시행일) does not matter.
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
                if let Some(d) = parse_korean_date(line) {
                    return d;
                }
            }
            continue;
        }
        if in_effective_article {
            // A 다만 proviso sets a later date for specific provisions only.
            let main = line.split("다만").next().unwrap_or(line);
            if let Some(d) = parse_korean_date(main) {
                return d;
            }
        } else if !in_article && line.contains("부터 시행") && !line.contains("유효기간") {
            // Only an unnumbered effective-date sentence outside any article may set the
            // addendum date; dates inside 경과조치/적용례 articles are their own dates.
            if let Some(d) = parse_korean_date(line) {
                return d;
            }
        }
    }
    default
}

/// Titles of the bill's own `부칙` provisions. Only these end an inserted-unit body inside a
/// cross-statute block; inserted article headings such as `다른 법률과의 관계` or `신고` do not.
fn is_addendum_provision_title(title: &str) -> bool {
    ["시행일", "경과조치", "적용례", "유효기간", "재검토"]
        .iter()
        .any(|k| title.contains(k))
        || ["다른 법률의 개정", "다른 법률의 폐지", "다른 법령의 개정", "다른 법령의 폐지"]
            .iter()
            .any(|k| title.contains(k))
}

/// Expected number of the bill's next `부칙` article (`제3조` → `제4조`). Used only as an extra
/// boundary hint inside an inserted-unit body; `제N조의M` returns `None`.
fn next_addendum_article(article: &str) -> Option<String> {
    let num = article.strip_prefix('제')?.strip_suffix('조')?;
    if !num.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let n: u32 = num.parse().ok()?;
    Some(format!("제{}조", n + 1))
}

/// Parses a single partial-amendment directive at `lines[idx]`, returning the op and next index.
fn parse_directive_at(
    doc: &DocUid,
    lines: &[&str],
    idx: usize,
    in_addendum: bool,
    next_addendum_article: Option<&str>,
) -> Option<(PartialAmendOp, usize)> {
    let line = lines[idx].trim();

    if let Some(caps) = replace_re().captures(line) {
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

    if let Some(caps) = insert_re().captures(line) {
        let target = parse_unit_coord(doc, &caps[1])?;
        let inline_text = caps[2].trim();
        let mut inserted = if !inline_text.is_empty() {
            inline_text.to_string()
        } else {
            String::new()
        };
        // Collect subsequent body lines until next directive/blank/addendum/header
        let mut next_idx = idx + 1;
        while next_idx < lines.len() {
            let next_trimmed = lines[next_idx].trim();
            // An article heading is a boundary only inside 부칙, and not when it
            // is the inserted unit's own heading (제3조 신설 -> 제3조(정의) …):
            // in the main body such a heading is inserted content, not a
            // terminator. 부칙-specific titles always terminate.
            let heading_boundary = in_addendum
                && addendum_article_re().captures(next_trimmed).is_some_and(|caps| {
                    let article = caps[1].trim();
                    if article == target.1 {
                        // The inserted article's own heading (`제5조(다른 법률과의 관계) …`) is
                        // body text regardless of its title.
                        return false;
                    }
                    if next_addendum_article == Some(article) {
                        // The bill's next 부칙 article by number (e.g. 제3조 → 제4조) ends the
                        // inserted body even if its title is not one of the known provisions.
                        return true;
                    }
                    let title = caps[2].trim();
                    is_addendum_provision_title(title)
                });
            if next_trimmed.is_empty()
                || is_addendum_start(next_trimmed)
                || heading_boundary
                || cross_statute_target_re().is_match(next_trimmed)
                || replace_re().is_match(next_trimmed)
                || insert_re().is_match(next_trimmed)
                || delete_re().is_match(next_trimmed)
                || renumber_re().is_match(next_trimmed)
            {
                break;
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
        let target = parse_unit_coord(doc, &caps[1])?;
        return Some((PartialAmendOp::DeleteUnit { target }, idx + 1));
    }

    if let Some(caps) = renumber_re().captures(line) {
        let from = parse_unit_coord(doc, &caps[1])?;
        let to = parse_unit_coord(doc, &caps[2])?;
        return Some((PartialAmendOp::RenumberUnit { from, to }, idx + 1));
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
                current_block = Some(CrossStatuteAmendment {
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
                flush(&mut current_block, &mut results);
            }
            idx += 1;
            continue;
        }

        let next_article = current_addendum_article
            .as_deref()
            .and_then(next_addendum_article);
        if let Some(block) = current_block.as_mut() {
            if let Some((op, next_idx)) = parse_directive_at(
                &block.target_doc,
                &lines,
                idx,
                true,
                next_article.as_deref(),
            ) {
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
    let mut in_cross_statute = false;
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
            in_cross_statute = false;
            idx += 1;
            continue;
        }

        if in_addendum {
            if cross_statute_header_re().is_match(line) {
                in_cross_statute = true;
                idx += 1;
                continue;
            }
            if addendum_article_re().is_match(line) {
                in_cross_statute = false;
            }
            if in_cross_statute || cross_statute_target_re().is_match(line) {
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

        if let Some((op, next_idx)) = parse_directive_at(doc, &lines, idx, false, None) {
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

/// Writes a deterministic `klaw.spec.v1.bill_patch` JSONL stream after validating `Conservation`.
pub fn write_bill_patch_jsonl<W: Write>(
    writer: &mut W,
    patches: &[LegislativePatch],
    conservation: Conservation,
) -> Result<(), PatcherError> {
    conservation.validate()?;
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
