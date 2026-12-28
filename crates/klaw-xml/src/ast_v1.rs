//! `klaw.spec.v1.ast` 정규 타입 변환·직렬화·검증 모듈 (`klaw-ingest#2`, `#8`).
//!
//! `klaw_xml::Law` 원문 파싱 결과를 `klaw-spec@v0.1.0` 의 정규 계약
//! (`DocUid`, `UnitCoord`, `ScopeEnvelope`, `AstUnit`, `StreamHeader`, `Conservation`)으로
//! 변환하고 배타적 원자 임시 파일 교체로 JSONL 스트림을 방출·검증한다.

use crate::kdocs;
use crate::py::{decimal_value, is_space, strip, Int};
use crate::Law;
use klaw_spec::{
    AstUnit, CalendarDate, Conservation, CorpusKind, DocRole, DocUid, Lifecycle, ScopeEnvelope,
    StreamHeader, UnitCoord, ValidWindow,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const AST_V1_SCHEMA_ID: &str = "klaw.spec.v1.ast";
pub const AST_V1_PRODUCER: &str = "klaw-xml";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

const MOK_CHARS: [char; 28] = [
    '가', '나', '다', '라', '마', '바', '사', '아', '자', '차', '카', '타', '파', '하', '거', '너',
    '더', '러', '머', '버', '서', '어', '저', '처', '커', '터', '퍼', '허',
];

/// 문서 단위 정규 AST 묶음.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LegalDocumentAst {
    pub doc_uid: DocUid,
    pub title: String,
    pub units: Vec<AstUnit>,
}

/// CLI `--corpus` 문자열을 `CorpusKind` 로 해석한다.
pub fn parse_corpus_kind(raw: &str) -> Result<CorpusKind, String> {
    match raw.trim() {
        "law" => Ok(CorpusKind::Law),
        "admin_rule" | "admrul" => Ok(CorpusKind::AdminRule),
        "local_ordinance" | "ordin" => Ok(CorpusKind::LocalOrdinance),
        "precedent" | "prec" => Ok(CorpusKind::Precedent),
        "constitutional_decision" | "detc" => Ok(CorpusKind::ConstitutionalDecision),
        "interpretation" | "expc" | "decc" => Ok(CorpusKind::Interpretation),
        "bill" => Ok(CorpusKind::Bill),
        "treaty" | "trty" => Ok(CorpusKind::Treaty),
        other => Err(format!(
            "unknown corpus kind `{other}` (expected law, admin_rule, local_ordinance, precedent, constitutional_decision, interpretation, bill, treaty)"
        )),
    }
}

/// `YYYYMMDD` (전각 유니코드 10진 숫자 포함), `YYYYMMDDHHMMSS`, `YYYY-MM-DD`,
/// `YYYY-MM-DD[ T]HH:MM:SS[.fraction][Z|±HH:MM]` 문자열을 엄격한 그레고리력
/// `CalendarDate` 로 변환한다. 전각 숫자·전각 하이픈/콜론 ISO 표기도 받는다.
/// 시간대 오프셋은 범위만 검증하고 날짜 부분은 표기 그대로 쓴다(변환 없음).
pub fn parse_calendar_date_flexible(raw: &str) -> Result<CalendarDate, String> {
    let normalized: String = raw
        .trim()
        .chars()
        .map(|c| match decimal_value(c) {
            Some(d) => char::from_digit(d, 10).unwrap(),
            None if c == '－' || c == '−' => '-',
            None if c == '：' => ':',
            None => c,
        })
        .collect();
    let s = normalized.as_str();
    if s.is_empty() {
        return Err("empty calendar date".to_string());
    }
    if s.len() == 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-' {
        return CalendarDate::parse(s).map_err(|e| e.to_string());
    }
    if let Some((date_part, time_part)) = s.split_once([' ', 'T']) {
        if date_part.len() == 10
            && date_part.as_bytes()[4] == b'-'
            && date_part.as_bytes()[7] == b'-'
        {
            let t = time_part.trim();
            // Optional fractional seconds and timezone (Z or ±HH:MM / ±HHMM).
            let (t, tz_ok) = if let Some(x) = t.strip_suffix(['Z', 'z']) {
                (x, true)
            } else if let Some(pos) = t.rfind(['+', '-']) {
                let (head, tz) = t.split_at(pos);
                let digits: String = tz[1..].chars().filter(|c| *c != ':').collect();
                let ok = digits.len() == 4
                    && digits.is_ascii()
                    && digits.bytes().all(|b| b.is_ascii_digit())
                    && match (digits[0..2].parse::<u8>(), digits[2..4].parse::<u8>()) {
                        (Ok(h), Ok(m)) => (h < 14 && m < 60) || (h == 14 && m == 0),
                        _ => false,
                    };
                (head, ok)
            } else {
                (t, true)
            };
            let (t, frac_ok) = match t.split_once('.') {
                Some((head, frac)) => (
                    head,
                    !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()),
                ),
                None => (t, true),
            };
            let parts: Vec<&str> = t.split(':').collect();
            if tz_ok
                && frac_ok
                && parts.len() == 3
                && parts.iter().all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit()))
            {
                let hh: u8 = parts[0].parse().map_err(|_| format!("invalid hour in `{s}`"))?;
                let mm: u8 = parts[1].parse().map_err(|_| format!("invalid minute in `{s}`"))?;
                let ss: u8 = parts[2].parse().map_err(|_| format!("invalid second in `{s}`"))?;
                if hh < 24 && mm < 60 && ss < 60 {
                    return CalendarDate::parse(date_part).map_err(|e| e.to_string());
                }
            }
            return Err(format!("invalid timestamp time component in `{s}`"));
        }
    }
    if s.chars().all(|c| decimal_value(c).is_some()) {
        let digits: String = s
            .chars()
            .map(|c| char::from_digit(decimal_value(c).unwrap(), 10).unwrap())
            .collect();
        if digits.len() == 8 {
            let y: u16 = digits[0..4]
                .parse()
                .map_err(|_| format!("invalid year in `{s}`"))?;
            let m: u8 = digits[4..6]
                .parse()
                .map_err(|_| format!("invalid month in `{s}`"))?;
            let d: u8 = digits[6..8]
                .parse()
                .map_err(|_| format!("invalid day in `{s}`"))?;
            return CalendarDate::new(y, m, d).map_err(|e| e.to_string());
        }
        if digits.len() == 14 {
            let hh: u8 = digits[8..10]
                .parse()
                .map_err(|_| format!("invalid hour in `{s}`"))?;
            let mm: u8 = digits[10..12]
                .parse()
                .map_err(|_| format!("invalid minute in `{s}`"))?;
            let ss: u8 = digits[12..14]
                .parse()
                .map_err(|_| format!("invalid second in `{s}`"))?;
            if hh >= 24 || mm >= 60 || ss >= 60 {
                return Err(format!("out-of-range HHMMSS in `{s}`"));
            }
            let y: u16 = digits[0..4]
                .parse()
                .map_err(|_| format!("invalid year in `{s}`"))?;
            let m: u8 = digits[4..6]
                .parse()
                .map_err(|_| format!("invalid month in `{s}`"))?;
            let d: u8 = digits[6..8]
                .parse()
                .map_err(|_| format!("invalid day in `{s}`"))?;
            return CalendarDate::new(y, m, d).map_err(|e| e.to_string());
        }
    }
    Err(format!(
        "expected YYYYMMDD, YYYYMMDDHHMMSS, YYYY-MM-DD, or ISO timestamp (YYYY-MM-DD[ T]HH:MM:SS[.frac][Z|±HH:MM|±HHMM]), got `{s}`"
    ))
}

/// `Law` 메타데이터에서 `CorpusKind` 를 결정론적으로 추론한다.
pub fn infer_corpus_kind(law: &Law, explicit: Option<CorpusKind>) -> CorpusKind {
    if let Some(c) = explicit {
        return c;
    }
    if let Some(doc) = law.doc.as_deref() {
        return match doc {
            "detc" => CorpusKind::ConstitutionalDecision,
            "prec" => CorpusKind::Precedent,
            "trty" => CorpusKind::Treaty,
            "school" | "public" | "pi" | "admbyl" | "admrulOldAndNew" => CorpusKind::AdminRule,
            "ordinbyl" | "lnkOrd" => CorpusKind::LocalOrdinance,
            d if kdocs::is_case_kind(d) => CorpusKind::Interpretation,
            _ => CorpusKind::Law,
        };
    }
    let kd = law.kind.trim();
    let nm = law.name.trim();
    let lv = kdocs::level_of_statute(kd, nm);
    if matches!(kd, "C0001" | "C0002")
        || kd.contains("조례")
        || kd.contains("자치")
        || kd.contains("교육규칙")
        || nm.ends_with("조례")
        || (!law.org.trim().is_empty() && matches!(lv, 5 | 6))
    {
        CorpusKind::LocalOrdinance
    } else if lv == 4
        || kd.contains("훈령")
        || kd.contains("예규")
        || kd.contains("고시")
        || kd.contains("공고")
        || kd.contains("지침")
        || kd.contains("행정규칙")
        || kd.contains("학칙")
        || kd.starts_with("학교")
    {
        CorpusKind::AdminRule
    } else {
        CorpusKind::Law
    }
}

/// `Law` 메타데이터에서 `DocRole` 을 결정한다.
pub fn infer_doc_role(law: &Law) -> DocRole {
    if let Some(doc) = law.doc.as_deref() {
        if doc == "elaw" {
            return DocRole::EnglishTranslation;
        }
        if doc == "eflaw_history" || law.old_version == Some(true) {
            return DocRole::HistoricalEdition;
        }
        if kdocs::is_case_kind(doc) {
            return DocRole::CaseRuling;
        }
        if kdocs::is_aux_kind(doc) || kdocs::is_annex_kind(doc) {
            return DocRole::AuxComparison;
        }
    } else if law.old_version == Some(true) {
        return DocRole::HistoricalEdition;
    }
    DocRole::PrimaryNorm
}

/// 법령 위계 수준(`0..=9`, Lean 커널 `KLawC/Core/Level.lean` 및 `kdocs::level_of` 동일 규약:
/// 헌법=0, 법률/조약=1, 대통령령=2, 총리령/부령/헌법기관규칙=3, 행정규칙/학칙=4, 조례=5, 자치규칙=6, 사건/보조=9)을 결정한다.
pub fn infer_hierarchy_level(law: &Law, corpus: CorpusKind) -> Result<u8, String> {
    if let Some(lv) = law.level {
        if !(0..=9).contains(&lv) {
            return Err(format!("law.level out of range 0..=9: {lv}"));
        }
        return Ok(lv as u8);
    }
    if matches!(
        corpus,
        CorpusKind::Precedent | CorpusKind::ConstitutionalDecision | CorpusKind::Interpretation
    ) {
        return Ok(9);
    }
    if corpus == CorpusKind::Treaty {
        return Ok(1);
    }
    let kd = law.kind.trim();
    let mut lv = kdocs::level_of_statute(kd, &law.name);
    if corpus == CorpusKind::LocalOrdinance && lv < 5 {
        lv = if kd == "C0002" || kd.contains("규칙") {
            6
        } else {
            5
        };
    } else if corpus == CorpusKind::AdminRule && lv < 4 {
        lv = 4;
    }
    Ok(lv.clamp(0, 9) as u8)
}

fn extract_mst(law: &Law) -> String {
    let stem = Path::new(&law.file)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim();
    if !stem.is_empty() {
        stem.to_string()
    } else if law.sha256.len() >= 12 {
        law.sha256[..12].to_string()
    } else {
        law.id.clone()
    }
}

fn resolve_eff_date(law: &Law) -> Result<CalendarDate, String> {
    let candidates = [
        law.effective.as_str(),
        law.prom_date.as_str(),
        law.doc_date.as_deref().unwrap_or(""),
        law.reg_date.as_deref().unwrap_or(""),
        law.base_date.as_str(),
    ];
    for cand in candidates {
        let trimmed = cand.trim();
        if !trimmed.is_empty() {
            return parse_calendar_date_flexible(trimmed);
        }
    }
    Err(format!(
        "missing valid effective/promulgation calendar date for document id=`{}` file=`{}`",
        law.id, law.file
    ))
}

fn format_jo_small(v: i64) -> String {
    if v <= 0 {
        return "제0조".to_string();
    }
    let no = v / 1000;
    let br = v % 1000;
    if br == 0 {
        format!("제{no}조")
    } else {
        format!("제{no}조의{br}")
    }
}

/// `Int` 조문 코드(`no * 1000 + branch`, 비법령 섹션 `sec * SEC + num`, 조약 부속서 `sec * 1_000_000 + code`)를
/// 정규 `ArtCode` 로 변환한다.
pub fn format_art_code_for_doc(code: &Int, doc_kind: Option<&str>) -> String {
    match code {
        Int::Small(v) => {
            if *v <= 0 {
                return "제0조".to_string();
            }
            if doc_kind == Some("trty") && *v >= 1_000_000 {
                let sec = *v / 1_000_000;
                let rem = *v % 1_000_000;
                return format!("부속서{sec}:{}", format_jo_small(rem));
            }
            if *v >= kdocs::SEC {
                let sec = *v / kdocs::SEC;
                if let Some(sec_name) = kdocs::try_sec_name_of(sec) {
                    let ord = *v % kdocs::SEC;
                    return if ord == 0 {
                        sec_name.to_string()
                    } else {
                        format!("{sec_name}:{ord}")
                    };
                }
            }
            format_jo_small(*v)
        }
        Int::Big(s) => {
            if s.len() <= 3 {
                let br = s.trim_start_matches('0');
                if br.is_empty() {
                    "제0조".to_string()
                } else {
                    format!("제0조의{br}")
                }
            } else {
                let (no, br_raw) = s.split_at(s.len() - 3);
                let br = br_raw.trim_start_matches('0');
                if br.is_empty() {
                    format!("제{no}조")
                } else {
                    format!("제{no}조의{br}")
                }
            }
        }
    }
}

/// `Int` 조문 코드(`no * 1000 + branch`)를 정규 `ArtCode` (`제1조`, `제10조의2` 등)로 변환한다.
pub fn format_art_code(code: &Int) -> String {
    format_art_code_for_doc(code, None)
}

pub fn format_para_no(no: &Int) -> Option<u32> {
    match no {
        Int::Small(v) if *v > 0 => u32::try_from(*v).ok(),
        _ => None,
    }
}

pub fn format_item_code(no: &Int, fallback_idx: usize) -> String {
    match no {
        Int::Small(v) if *v > 0 => {
            let main = *v / 1000;
            let br = *v % 1000;
            if main == 0 {
                format!("{br}")
            } else if br == 0 {
                format!("{main}")
            } else {
                format!("{main}의{br}")
            }
        }
        Int::Big(s) if s.len() > 3 => {
            let (main, br_raw) = s.split_at(s.len() - 3);
            let br = br_raw.trim_start_matches('0');
            if br.is_empty() {
                main.to_string()
            } else {
                format!("{main}의{br}")
            }
        }
        _ => format!("idx{}", fallback_idx + 1),
    }
}

pub fn format_sub_code(no: &Int, fallback_idx: usize) -> String {
    match no {
        Int::Small(v) if (1..=28).contains(v) => MOK_CHARS[(*v - 1) as usize].to_string(),
        Int::Small(v) if *v > 28 => v.to_string(),
        _ => format!("sub{}", fallback_idx + 1),
    }
}

/// `UnitCoord` 의 구조적 불변식을 검증한다(`ksem-front sentence-ir` 입력 계약과 동일 기준).
pub fn validate_unit_coord(line_no: usize, coord: &UnitCoord) -> Result<(), String> {
    let UnitCoord(doc, art, para, item, sub) = coord;
    if doc.raw_id.trim().is_empty() {
        return Err(format!("line {line_no}: DocUid.raw_id is empty"));
    }
    if doc.mst.trim().is_empty() {
        return Err(format!("line {line_no}: DocUid.mst is empty"));
    }
    if art.trim().is_empty() {
        return Err(format!("line {line_no}: ArtCode is empty"));
    }
    if *para == Some(0) {
        return Err(format!("line {line_no}: ParaNo must be >= 1 (got 0)"));
    }
    if item.as_deref().is_some_and(|s| s.trim().is_empty()) {
        return Err(format!("line {line_no}: ItemCode cannot be empty string"));
    }
    if sub.as_deref().is_some_and(|s| s.trim().is_empty()) {
        return Err(format!("line {line_no}: SubCode cannot be empty string"));
    }
    if item.is_none() && sub.is_some() {
        return Err(format!(
            "line {line_no}: SubCode cannot be present without parent ItemCode"
        ));
    }
    Ok(())
}

fn balanced_paren_end(s: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    for (i, c) in s.char_indices() {
        if c == open {
            depth += 1;
        } else if c == close {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(i + c.len_utf8());
            }
        }
    }
    None
}

fn take_decimal_prefix(s: &str) -> Option<&str> {
    let end = s
        .find(|c: char| decimal_value(c).is_none())
        .unwrap_or(s.len());
    if end == 0 {
        None
    } else {
        Some(&s[end..])
    }
}

/// 조문 `art.text` 가 `제N조(제목)` 머리말 외의 실질 도입부 본문을 포함하는지 판정한다.
fn has_prose_beyond_art_head(text: &str) -> bool {
    let t = strip(text);
    if t.is_empty() {
        return false;
    }
    let Some(after_je) = t.strip_prefix('제') else {
        return true;
    };
    let Some(after_no) = take_decimal_prefix(after_je.trim_start_matches(is_space)) else {
        return true;
    };
    let Some(mut rest) = after_no.trim_start_matches(is_space).strip_prefix('조') else {
        return true;
    };
    if let Some(after_ui) = rest.trim_start_matches(is_space).strip_prefix('의') {
        if let Some(after_br) = take_decimal_prefix(after_ui.trim_start_matches(is_space)) {
            rest = after_br;
        } else {
            return true;
        }
    }
    let rest = rest.trim_start_matches(is_space);
    if rest.is_empty() {
        return false;
    }
    let first_ch = rest.chars().next().unwrap();
    let paren_pair = match first_ch {
        '(' => Some(('(', ')')),
        '（' => Some(('（', '）')),
        '[' => Some(('[', ']')),
        '［' => Some(('［', '］')),
        _ => None,
    };
    if let Some((op, cl)) = paren_pair {
        let line_end = rest.find('\n').unwrap_or(rest.len());
        if let Some(end) = balanced_paren_end(&rest[..line_end], op, cl) {
            return !strip(&rest[end..]).is_empty();
        }
    }
    true
}

fn find_expiry_date(
    law: &Law,
    art: &Int,
    para: Option<&Int>,
    item: Option<&Int>,
) -> Result<Option<CalendarDate>, String> {
    let zero = Int::Small(0);
    let p_code = para.unwrap_or(&zero);
    let i_code = item.unwrap_or(&zero);
    let mut earliest: Option<CalendarDate> = None;
    for t in &law.expiry.targets {
        let art_match = &t.art == art;
        let para_match = t.para.is_zero() || &t.para == p_code;
        let item_match = t.item.is_zero() || (&t.para == p_code && &t.item == i_code);
        if art_match && para_match && item_match {
            let [y, m, d] = t.expires;
            let y16 =
                u16::try_from(y).map_err(|_| format!("expiry year out of u16 range: {y}"))?;
            let m8 =
                u8::try_from(m).map_err(|_| format!("expiry month out of u8 range: {m}"))?;
            let d8 = u8::try_from(d).map_err(|_| format!("expiry day out of u8 range: {d}"))?;
            let dt = CalendarDate::new(y16, m8, d8).map_err(|e| e.to_string())?;
            earliest = Some(match earliest {
                Some(cur) if cur <= dt => cur,
                _ => dt,
            });
        }
    }
    Ok(earliest)
}

#[allow(clippy::too_many_arguments)]
fn build_envelope(
    law: &Law,
    doc_role: DocRole,
    hierarchy_level: u8,
    base_from: CalendarDate,
    art_eff_override: Option<&str>,
    art_no_sem: bool,
    deleted: bool,
    expiry_to: Option<CalendarDate>,
    as_of: Option<CalendarDate>,
) -> Result<ScopeEnvelope, String> {
    let from = match art_eff_override.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => parse_calendar_date_flexible(raw)?,
        None => base_from,
    };
    // A reversed window on a deleted/historical unit is data noise already
    // conveyed by lifecycle; drop the expiry instead of failing the whole
    // document. On a live unit it remains a hard error.
    let expiry_to = match expiry_to {
        Some(to) if to < from && (deleted || law.old_version == Some(true)) => None,
        other => other,
    };
    if let Some(to) = expiry_to {
        if to < from {
            return Err(format!(
                "valid_window.to ({to}) precedes valid_window.from ({from}) in document `{}`",
                law.id
            ));
        }
    }

    // With as_of, the reference date decides: a historical edition inside its
    // window was Live then, and an upcoming law past its start is Live.
    // Deleted stays Deleted (no deletion date is known).
    let lifecycle = if let Some(ref_dt) = as_of {
        if deleted {
            Lifecycle::Deleted
        } else if from > ref_dt {
            Lifecycle::Future
        } else if expiry_to.is_some_and(|to| to < ref_dt) {
            Lifecycle::Expired
        } else {
            Lifecycle::Live
        }
    } else if deleted {
        Lifecycle::Deleted
    } else if law.old_version == Some(true) {
        Lifecycle::Expired
    } else if law.doc.as_deref() == Some("eflaw_upcoming") || from.year() == 9999 {
        Lifecycle::Future
    } else {
        Lifecycle::Live
    };

    let doc_sem_allowed = match law.doc.as_deref() {
        Some(dk) => !kdocs::default_no_sem(dk),
        None => matches!(doc_role, DocRole::PrimaryNorm | DocRole::CaseRuling),
    };
    let norm_semantic_enabled = !law.context
        && !art_no_sem
        && !deleted
        && law.old_version != Some(true)
        && !matches!(
            doc_role,
            DocRole::AuxComparison | DocRole::EnglishTranslation
        )
        && doc_sem_allowed;

    let env = ScopeEnvelope {
        lifecycle,
        doc_role,
        hierarchy_level,
        norm_semantic_enabled,
        is_context_skeleton: law.context,
        valid_window: ValidWindow {
            from,
            to: expiry_to,
        },
    };
    env.validate()?;
    Ok(env)
}

/// `klaw_xml::Law` 한 건을 정규 `LegalDocumentAst` (`klaw.spec.v1.ast`) 로 변환한다.
pub fn law_to_ast_v1(
    law: &Law,
    corpus_hint: Option<CorpusKind>,
) -> Result<LegalDocumentAst, String> {
    law_to_ast_v1_with_as_of(law, corpus_hint, None)
}

/// 기준일(`as_of`)을 지정해 `klaw_xml::Law` 한 건을 정규 `LegalDocumentAst` 로 변환한다.
pub fn law_to_ast_v1_with_as_of(
    law: &Law,
    corpus_hint: Option<CorpusKind>,
    as_of: Option<CalendarDate>,
) -> Result<LegalDocumentAst, String> {
    let raw_id = law.id.trim();
    if raw_id.is_empty() {
        return Err(format!(
            "cannot build DocUid with empty raw_id (file=`{}`)",
            law.file
        ));
    }
    if let Some(doc) = law.doc.as_deref() {
        if !kdocs::is_valid_doc(doc) {
            return Err(format!("unknown document kind `{doc}` for document `{}`", law.id));
        }
    }
    let corpus = infer_corpus_kind(law, corpus_hint);
    if corpus_hint.is_some() {
        if let Some(lv) = law.level {
            let ok = match corpus {
                CorpusKind::Law | CorpusKind::Bill => (0..=3).contains(&lv),
                CorpusKind::Treaty => lv == 1,
                CorpusKind::AdminRule => lv == 4,
                CorpusKind::LocalOrdinance => (5..=6).contains(&lv),
                CorpusKind::Precedent
                | CorpusKind::ConstitutionalDecision
                | CorpusKind::Interpretation => lv == 9,
            };
            if !ok {
                return Err(format!(
                    "corpus hint {corpus:?} conflicts with law.level {lv} for document `{}`",
                    law.id
                ));
            }
        }
    }
    let doc_role = infer_doc_role(law);
    let hierarchy_level = infer_hierarchy_level(law, corpus)?;
    let eff_date = resolve_eff_date(law)?;
    let mst = extract_mst(law);

    let doc_uid = DocUid {
        corpus,
        raw_id: raw_id.to_string(),
        mst,
        eff_date,
    };

    let mut units = Vec::new();
    let mut seen_art_codes: HashSet<String> = HashSet::with_capacity(law.articles.len());

    for art in &law.articles {
        let base_art_code = format_art_code_for_doc(&art.code, law.doc.as_deref());
        let art_code = if seen_art_codes.insert(base_art_code.clone()) {
            base_art_code
        } else {
            let mut dup = 2usize;
            loop {
                let cand = format!("{base_art_code}#{dup}");
                if seen_art_codes.insert(cand.clone()) {
                    break cand;
                }
                dup += 1;
            }
        };
        let heading_opt = (!art.title.trim().is_empty()).then(|| art.title.clone());
        let art_eff = art.effective.as_deref();

        if art.paras.is_empty() {
            let expiry_to = find_expiry_date(law, &art.code, None, None)?;
            let env = build_envelope(
                law,
                doc_role,
                hierarchy_level,
                eff_date,
                art_eff,
                art.no_sem,
                art.deleted,
                expiry_to,
                as_of,
            )?;
            let coord = UnitCoord(doc_uid.clone(), art_code, None, None, None);
            validate_unit_coord(units.len() + 2, &coord)?;
            units.push(AstUnit {
                coord,
                heading: heading_opt,
                text: art.text.clone(),
                envelope: env,
            });
            continue;
        }

        let start_len = units.len();
        let mut heading_attached = false;

        // 조문 본문에 `제N조(제목)` 머리말 외의 도입부 문장(예: 직속 호 앞 본문)이 있으면 루트 조문 단위로 보존한다.
        // 단, 비법령 섹션처럼 art.text가 제목 그 자체인 경우(no_sem 섹션의 제목 복사)는
        // heading과 중복 방출하지 않는다 (INV-02). --ctx 직속 호 조문은 루트 골격을 낸다.
        let title_only = !art.title.trim().is_empty()
            && strip(&art.text) == strip(&art.title);
        let ctx_direct_root = law.context
            && art.paras.iter().any(|para| format_para_no(&para.no).is_none())
            && !art
                .paras
                .iter()
                .any(|para| format_para_no(&para.no).is_none() && !strip(&para.text).is_empty());
        if (has_prose_beyond_art_head(&art.text) && !title_only) || ctx_direct_root {
            let expiry_to = find_expiry_date(law, &art.code, None, None)?;
            let env = build_envelope(
                law,
                doc_role,
                hierarchy_level,
                eff_date,
                art_eff,
                art.no_sem,
                art.deleted,
                expiry_to,
                as_of,
            )?;
            let coord = UnitCoord(doc_uid.clone(), art_code.clone(), None, None, None);
            validate_unit_coord(units.len() + 2, &coord)?;
            heading_attached = true;
            units.push(AstUnit {
                coord,
                heading: heading_opt.clone(),
                text: art.text.clone(),
                envelope: env,
            });
        }

        for para in &art.paras {
            let para_no = format_para_no(&para.no);
            let para_deleted = art.deleted || para.deleted;
            let emit_para_unit = if para_no.is_none() {
                // `Para.no == 0` 은 조문 직속 호를 담기 위한 합성 래퍼이므로 비어 있지 않을 때만 내보낸다.
                !strip(&para.text).is_empty()
            } else {
                // 실제 항(①, ②, ...)은 일반 본문·하위 호 없음뿐 아니라 `--ctx` 골격이나 삭제 항일 때도 보존한다.
                !strip(&para.text).is_empty()
                    || para.items.is_empty()
                    || law.context
                    || para_deleted
            };

            if emit_para_unit {
                let expiry_to = find_expiry_date(law, &art.code, Some(&para.no), None)?;
                let env = build_envelope(
                    law,
                    doc_role,
                    hierarchy_level,
                    eff_date,
                    art_eff,
                    art.no_sem,
                    para_deleted,
                    expiry_to,
                    as_of,
                )?;
                let unit_heading = if !heading_attached {
                    heading_attached = true;
                    heading_opt.clone()
                } else {
                    None
                };
                let coord = UnitCoord(doc_uid.clone(), art_code.clone(), para_no, None, None);
                validate_unit_coord(units.len() + 2, &coord)?;
                units.push(AstUnit {
                    coord,
                    heading: unit_heading,
                    text: para.text.clone(),
                    envelope: env,
                });
            }

            let para_int_opt = para_no.is_some().then_some(&para.no);
            for (item_idx, item) in para.items.iter().enumerate() {
                let item_code = format_item_code(&item.no, item_idx);
                let item_deleted = para_deleted || item.deleted;
                if !strip(&item.text).is_empty()
                    || item.subs.is_empty()
                    || law.context
                    || item_deleted
                {
                    let expiry_to =
                        find_expiry_date(law, &art.code, para_int_opt, Some(&item.no))?;
                    let env = build_envelope(
                        law,
                        doc_role,
                        hierarchy_level,
                        eff_date,
                        art_eff,
                        art.no_sem,
                        item_deleted,
                        expiry_to,
                        as_of,
                    )?;
                    let unit_heading = if !heading_attached {
                        heading_attached = true;
                        heading_opt.clone()
                    } else {
                        None
                    };
                    let coord = UnitCoord(
                        doc_uid.clone(),
                        art_code.clone(),
                        para_no,
                        Some(item_code.clone()),
                        None,
                    );
                    validate_unit_coord(units.len() + 2, &coord)?;
                    units.push(AstUnit {
                        coord,
                        heading: unit_heading,
                        text: item.text.clone(),
                        envelope: env,
                    });
                }

                for (sub_idx, sub) in item.subs.iter().enumerate() {
                    let sub_code = format_sub_code(&sub.no, sub_idx);
                    let sub_deleted = item_deleted || sub.deleted;
                    let expiry_to =
                        find_expiry_date(law, &art.code, para_int_opt, Some(&item.no))?;
                    let env = build_envelope(
                        law,
                        doc_role,
                        hierarchy_level,
                        eff_date,
                        art_eff,
                        art.no_sem,
                        sub_deleted,
                        expiry_to,
                        as_of,
                    )?;
                    let coord = UnitCoord(
                        doc_uid.clone(),
                        art_code.clone(),
                        para_no,
                        Some(item_code.clone()),
                        Some(sub_code),
                    );
                    validate_unit_coord(units.len() + 2, &coord)?;
                    units.push(AstUnit {
                        coord,
                        heading: None,
                        text: sub.text.clone(),
                        envelope: env,
                    });
                }
            }
        }

        if units.len() == start_len {
            let expiry_to = find_expiry_date(law, &art.code, None, None)?;
            let env = build_envelope(
                law,
                doc_role,
                hierarchy_level,
                eff_date,
                art_eff,
                art.no_sem,
                art.deleted,
                expiry_to,
                as_of,
            )?;
            let coord = UnitCoord(doc_uid.clone(), art_code, None, None, None);
            validate_unit_coord(units.len() + 2, &coord)?;
            units.push(AstUnit {
                coord,
                heading: heading_opt,
                text: art.text.clone(),
                envelope: env,
            });
        }
    }

    if !law.addendum.trim().is_empty() {
        let env = build_envelope(
            law,
            doc_role,
            hierarchy_level,
            eff_date,
            None,
            false,
            false,
            None,
            as_of,
        )?;
        let coord = UnitCoord(doc_uid.clone(), "부칙".to_string(), None, None, None);
        validate_unit_coord(units.len() + 2, &coord)?;
        units.push(AstUnit {
            coord,
            heading: Some("부칙".to_string()),
            text: if law.context {
                String::new()
            } else {
                law.addendum.clone()
            },
            envelope: env,
        });
    }

    Ok(LegalDocumentAst {
        doc_uid,
        title: law.name.clone(),
        units,
    })
}

fn push_len_prefixed(out: &mut String, s: &str) {
    out.push_str(&s.len().to_string());
    out.push(':');
    out.push_str(s);
    out.push(';');
}

fn coord_key(coord: &UnitCoord) -> String {
    let UnitCoord(doc, art, para, item, sub) = coord;
    let mut out = String::new();
    push_len_prefixed(&mut out, &format!("{:?}", doc.corpus));
    push_len_prefixed(&mut out, &doc.raw_id);
    push_len_prefixed(&mut out, &doc.mst);
    push_len_prefixed(&mut out, &doc.eff_date.to_string());
    push_len_prefixed(&mut out, art);
    match para {
        Some(p) => push_len_prefixed(&mut out, &format!("S{p}")),
        None => push_len_prefixed(&mut out, "N"),
    }
    match item {
        Some(i) => push_len_prefixed(&mut out, &format!("S{i}")),
        None => push_len_prefixed(&mut out, "N"),
    }
    match sub {
        Some(s) => push_len_prefixed(&mut out, &format!("S{s}")),
        None => push_len_prefixed(&mut out, "N"),
    }
    out
}

fn validate_units_for_emit(
    units: &[AstUnit],
    conservation: &Conservation,
) -> Result<StreamHeader, String> {
    conservation.validate().map_err(|e| e.to_string())?;
    if units.is_empty() {
        return Err("refusing to emit vacuous 0-unit klaw.spec.v1.ast stream (INV-03)".into());
    }
    let mut seen_coords: HashSet<String> = HashSet::with_capacity(units.len());
    for (idx, u) in units.iter().enumerate() {
        validate_unit_coord(idx + 2, &u.coord)?;
        if !seen_coords.insert(coord_key(&u.coord)) {
            return Err(format!(
                "duplicate UnitCoord at unit #{idx}: {} {:?} {:?} {:?}",
                u.coord.1, u.coord.2, u.coord.3, u.coord.4
            ));
        }
        u.envelope
            .validate()
            .map_err(|e| format!("unit #{idx} envelope invalid: {e}"))?;
    }
    Ok(StreamHeader {
        schema_id: AST_V1_SCHEMA_ID.to_string(),
        producer: AST_V1_PRODUCER.to_string(),
        expected_rows: units.len() as u64,
    })
}

/// 검증된 `StreamHeader` + `AstUnit` JSONL 스트림을 임의의 `Write` 싱크에 기록한다.
pub fn write_ast_v1_writer<W: Write>(
    writer: &mut W,
    units: &[AstUnit],
    conservation: &Conservation,
) -> Result<StreamHeader, String> {
    let header = validate_units_for_emit(units, conservation)?;
    serde_json::to_writer(&mut *writer, &header).map_err(|e| e.to_string())?;
    writer.write_all(b"\n").map_err(|e| e.to_string())?;
    for u in units {
        serde_json::to_writer(&mut *writer, u).map_err(|e| e.to_string())?;
        writer.write_all(b"\n").map_err(|e| e.to_string())?;
    }
    writer.flush().map_err(|e| e.to_string())?;
    Ok(header)
}

fn create_exclusive_temp_file(out_path: &Path) -> Result<(File, PathBuf), String> {
    let parent = match out_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if !parent.exists() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create parent directory `{}`: {e}", parent.display()))?;
    }
    let Some(base_name) = out_path.file_name() else {
        return Err(format!("invalid output file path `{}`", out_path.display()));
    };
    let pid = std::process::id();
    for _ in 0..1000 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut tmp_name = OsString::from(".");
        tmp_name.push(base_name);
        tmp_name.push(format!(".{pid}.{seq}.{nanos}.tmp"));
        let cand = parent.join(tmp_name);
        match OpenOptions::new().write(true).create_new(true).open(&cand) {
            Ok(f) => return Ok((f, cand)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "cannot create exclusive temp file `{}`: {e}",
                    cand.display()
                ))
            }
        }
    }
    Err(format!(
        "failed to allocate unique temp file in `{}`",
        parent.display()
    ))
}

/// `StreamHeader` + `AstUnit` JSONL 스트림을 배타적 임시 파일 생성(`create_new`) 및 원자적 `rename`으로 기록한다.
pub fn emit_ast_v1_stream(
    out_path: &Path,
    units: &[AstUnit],
    conservation: &Conservation,
) -> Result<StreamHeader, String> {
    let header = validate_units_for_emit(units, conservation)?;

    if let Ok(meta) = std::fs::symlink_metadata(out_path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to overwrite symlink destination `{}`",
                out_path.display()
            ));
        }
        if meta.is_dir() {
            return Err(format!(
                "output path `{}` is a directory",
                out_path.display()
            ));
        }
    }

    let existing_perms = std::fs::metadata(out_path).ok().map(|m| m.permissions());
    let (file, tmp_path) = create_exclusive_temp_file(out_path)?;
    if let Some(perms) = existing_perms {
        let _ = file.set_permissions(perms);
    }

    let write_res = (|| -> Result<(), String> {
        let mut w = BufWriter::new(file);
        serde_json::to_writer(&mut w, &header).map_err(|e| e.to_string())?;
        w.write_all(b"\n").map_err(|e| e.to_string())?;
        for u in units {
            serde_json::to_writer(&mut w, u).map_err(|e| e.to_string())?;
            w.write_all(b"\n").map_err(|e| e.to_string())?;
        }
        w.flush().map_err(|e| e.to_string())?;
        let inner = w.into_inner().map_err(|e| e.error().to_string())?;
        inner.sync_all().map_err(|e| e.to_string())?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    if std::fs::symlink_metadata(out_path)
        .map(|m| m.is_dir() || m.file_type().is_symlink())
        .unwrap_or(false)
    {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "refusing to replace directory or symlink `{}`",
            out_path.display()
        ));
    }

    std::fs::rename(&tmp_path, out_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        format!(
            "atomic rename `{}` -> `{}` failed: {e}",
            tmp_path.display(),
            out_path.display()
        )
    })?;
    // fsync the parent directory so the rename itself is durable.
    #[cfg(unix)]
    {
        let parent = match out_path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }

    Ok(header)
}

fn read_strict_line<B: BufRead>(
    reader: &mut B,
    raw: &mut Vec<u8>,
    line_no: &mut usize,
) -> Result<Option<String>, String> {
    raw.clear();
    let n = reader
        .read_until(b'\n', raw)
        .map_err(|e| format!("line {}: read error: {e}", *line_no + 1))?;
    if n == 0 {
        return Ok(None);
    }
    *line_no += 1;
    if raw.last() == Some(&b'\n') {
        raw.pop();
        if raw.last() == Some(&b'\r') {
            raw.pop();
        }
    }
    let s = String::from_utf8(raw.clone())
        .map_err(|_| format!("line {}: invalid UTF-8 bytes", *line_no))?;
    if s.trim().is_empty() {
        return Err(format!("line {}: blank lines are not allowed", *line_no));
    }
    Ok(Some(s))
}

/// 임의의 `BufRead` 에서 `klaw.spec.v1.ast` JSONL 스트림을 읽고 헤더·행 수·좌표·봉투·빈 줄 부재를 엄격 검증한다.
pub fn verify_ast_v1_reader<B: BufRead>(
    mut reader: B,
) -> Result<(StreamHeader, Vec<AstUnit>), String> {
    let mut raw = Vec::new();
    let mut line_no = 0usize;

    let Some(first_line) = read_strict_line(&mut reader, &mut raw, &mut line_no)? else {
        return Err("empty stream: missing StreamHeader".to_string());
    };

    let header: StreamHeader = serde_json::from_str(&first_line)
        .map_err(|e| format!("invalid StreamHeader on line {line_no}: {e}"))?;
    if header.schema_id != AST_V1_SCHEMA_ID {
        return Err(format!(
            "unexpected schema_id `{}` (expected `{AST_V1_SCHEMA_ID}`)",
            header.schema_id
        ));
    }
    if header.producer.trim().is_empty() {
        return Err("StreamHeader.producer cannot be empty".into());
    }
    if header.expected_rows == 0 {
        return Err("vacuous StreamHeader with expected_rows == 0 rejected (INV-03)".into());
    }

    let mut units = Vec::new();
    let mut seen_coords: HashSet<String> = HashSet::new();
    while let Some(line) = read_strict_line(&mut reader, &mut raw, &mut line_no)? {
        let unit: AstUnit = serde_json::from_str(&line)
            .map_err(|e| format!("line {line_no}: invalid AstUnit JSON: {e}"))?;
        validate_unit_coord(line_no, &unit.coord)?;
        if !seen_coords.insert(coord_key(&unit.coord)) {
            return Err(format!(
                "line {line_no}: duplicate UnitCoord {} {:?} {:?} {:?}",
                unit.coord.1, unit.coord.2, unit.coord.3, unit.coord.4
            ));
        }
        unit.envelope
            .validate()
            .map_err(|e| format!("line {line_no}: invalid ScopeEnvelope: {e}"))?;
        units.push(unit);
    }

    let actual = units.len() as u64;
    if actual != header.expected_rows {
        return Err(format!(
            "StreamHeader row count mismatch: expected_rows={}, actual={actual}",
            header.expected_rows
        ));
    }

    Ok((header, units))
}

/// `klaw.spec.v1.ast` JSONL 파일의 헤더·스키마·건수 보존·좌표·봉투·알 수 없는 필드 거부를 검증한다.
pub fn verify_ast_v1_stream(path: &Path) -> Result<(StreamHeader, Vec<AstUnit>), String> {
    let f = File::open(path).map_err(|e| format!("cannot open `{}`: {e}", path.display()))?;
    verify_ast_v1_reader(BufReader::new(f))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expiry::{Expiry, ExpirySkipped, ExpiryTarget};
    use crate::signals::{SigInfo, Signal};
    use crate::{parse_law_bytes, write_law, Annex, Art, FineText, Item, Para, Sub};
    use std::collections::BTreeMap;

    fn sample_law() -> Law {
        let mut stats = BTreeMap::new();
        stats.insert("sections".to_string(), 2);
        Law {
            file: "snap/law/body/253527.xml".to_string(),
            sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .to_string(),
            id: "001706".to_string(),
            name: "시험기본법".to_string(),
            kind: "법률".to_string(),
            effective: "20260101".to_string(),
            prom_date: "20251201".to_string(),
            org: "법제처".to_string(),
            articles: vec![
                Art {
                    code: Int::Small(1000),
                    title: "목적".to_string(),
                    text: String::new(),
                    deleted: false,
                    paras: vec![Para {
                        no: Int::Small(1),
                        text: "이 법은 예시 규정을 정함을 목적으로 한다.".to_string(),
                        items: vec![Item {
                            no: Int::Small(1000),
                            text: "1. 정의".to_string(),
                            subs: vec![Sub {
                                no: Int::Small(1),
                                text: "가. 세부 항목".to_string(),
                                deleted: false,
                            }],
                            deleted: false,
                        }],
                        deleted: false,
                    }],
                    effective: None,
                    note_date: Some("2025. 12. 1.".to_string()),
                    note_detc: vec![(
                        "헌법불합치".to_string(),
                        vec!["2024헌마1".to_string()],
                        "20250101".to_string(),
                    )],
                    fine_text: Some(FineText {
                        all: "1천만원 이하".to_string(),
                        paras: vec![(Int::Small(1), "1천만원 이하".to_string())],
                    }),
                    no_sem: false,
                    no_sem_paras: false,
                    own_name: None,
                },
                Art {
                    code: Int::Small(2002),
                    title: "삭제조문".to_string(),
                    text: "제2조의2 삭제 <2025. 12. 1.>".to_string(),
                    deleted: true,
                    paras: vec![],
                    effective: None,
                    note_date: None,
                    note_detc: vec![],
                    fine_text: None,
                    no_sem: true,
                    no_sem_paras: false,
                    own_name: None,
                },
            ],
            amendment: String::new(),
            roundtrip_checked: 2,
            roundtrip_ok: 2,
            structure: "xml",
            eff_clause: None,
            addendum: "이 법은 공포한 날부터 시행한다.".to_string(),
            addendum_date: "20251201".to_string(),
            base_date: "20200101".to_string(),
            add_signals: Some(vec![
                (
                    Some("20251201".to_string()),
                    Signal {
                        kind: "date",
                        info: SigInfo::Date(2026, 1, 1, "2026년 1월 1일".to_string()),
                        quote: "2026년 1월 1일부터 시행".to_string(),
                    },
                ),
                (
                    None,
                    Signal {
                        kind: "word",
                        info: SigInfo::Word("경과조치".to_string()),
                        quote: "경과조치".to_string(),
                    },
                ),
            ]),
            annex_known: true,
            annex_unsure: false,
            annexes: vec![Annex {
                kind: 1,
                code: Int::Big("99999999999999999999000".to_string()),
                title: "과태료 기준".to_string(),
                text: "과태료 100만원".to_string(),
            }],
            expiry: Expiry {
                targets: vec![ExpiryTarget {
                    art: Int::Small(1000),
                    para: Int::Small(1),
                    item: Int::Small(0),
                    expires: [2030, 12, 31],
                    prom: [2025, 12, 1],
                    mark: None,
                    quote: "제1조제1항의 개정규정은 2030년 12월 31일까지 효력을 가진다".to_string(),
                }],
                skipped: vec![ExpirySkipped {
                    why: "no_target",
                    prom: Some([2025, 12, 1]),
                    quote: "기타".to_string(),
                    tgt: Some((Int::Small(1000), Int::Small(0), Int::Small(0))),
                }],
            },
            context: false,
            doc: None,
            doc_date: None,
            reg_date: None,
            old_version: None,
            own_name: None,
            level: None,
            case_atom: None,
            fams: None,
            fam: None,
            ratified: None,
            doc_stats: Some(stats),
            alias_text: Some(String::new()),
            skipped_checks: vec![],
        }
    }

    #[test]
    fn serde_write_law_preserves_python_compatible_format_and_big_ints() {
        let law = sample_law();
        let mut out = String::new();
        write_law(&mut out, &law);
        assert!(out.starts_with("{\"file\": \"snap/law/body/253527.xml\", \"sha256\": "));
        assert!(out.contains("\"code\": 99999999999999999999000, \"title\": \"과태료 기준\""));
        assert!(out.contains("\"add_signals\": [[\"20251201\", \"date\", {\"date\": [2026, 1, 1], \"text\": \"2026년 1월 1일\"}, \"2026년 1월 1일부터 시행\"], [null, \"word\", {\"word\": \"경과조치\"}, \"경과조치\"]]"));
        assert!(!out.contains("\"alias_text\""));
        assert!(!out.contains("\"context\""));
        assert!(!out.contains("\"annex_unsure\""));
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("valid JSON");
        assert_eq!(parsed["id"], "001706");
        assert_eq!(parsed["articles"][0]["paras"][0]["deleted"], false);
        assert!(parsed["articles"][0]["paras"][0]["items"][0]
            .get("deleted")
            .is_none());
    }

    #[test]
    fn klaw_spec_golden_vector_roundtrips_cleanly() {
        let tmp = std::env::temp_dir().join(format!("klaw-ast-golden-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let golden_path = tmp.join("golden_ast.jsonl");
        let golden = concat!(
            "{\"schema_id\": \"klaw.spec.v1.ast\", \"producer\": \"klaw-spec-test\", \"expected_rows\": 1}\n",
            "{\"coord\": [{\"corpus\": \"law\", \"raw_id\": \"001706\", \"mst\": \"253527\", \"eff_date\": \"2026-01-01\"}, \"제1조\", 1, null, null], \"heading\": \"목적\", \"text\": \"이 법은 예시 규정을 정함을 목적으로 한다.\", \"envelope\": {\"lifecycle\": \"live\", \"doc_role\": \"primary_norm\", \"hierarchy_level\": 2, \"norm_semantic_enabled\": true, \"is_context_skeleton\": false, \"valid_window\": {\"from\": \"2026-01-01\", \"to\": null}}}\n"
        );
        std::fs::write(&golden_path, golden).unwrap();

        let (hdr, units) = verify_ast_v1_stream(&golden_path).expect("golden vector valid");
        assert_eq!(hdr.expected_rows, 1);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].coord.0.corpus, CorpusKind::Law);
        assert_eq!(units[0].coord.1, "제1조");
        assert_eq!(units[0].coord.2, Some(1));
        assert_eq!(units[0].heading.as_deref(), Some("목적"));

        let reemit_path = tmp.join("reemitted_ast.jsonl");
        let cons = Conservation {
            input: 1,
            ok: 1,
            failed: 0,
            skipped: 0,
        };
        emit_ast_v1_stream(&reemit_path, &units, &cons).expect("re-emit golden vector");
        let (_, reparsed) = verify_ast_v1_stream(&reemit_path).expect("re-verify golden vector");
        assert_eq!(units, reparsed);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn positive_and_negative_controls_for_ast_v1_contract() {
        let tmp = std::env::temp_dir().join(format!("klaw-ast-controls-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);

        let law = sample_law();
        let doc_ast = law_to_ast_v1(&law, None).expect("convert sample law");
        assert_eq!(doc_ast.doc_uid.corpus, CorpusKind::Law);
        assert_eq!(doc_ast.doc_uid.mst, "253527");
        assert_eq!(doc_ast.units.len(), 5); // + 부칙 단위
        assert_eq!(doc_ast.units[0].coord.1, "제1조");
        assert_eq!(doc_ast.units[0].coord.2, Some(1));
        assert_eq!(doc_ast.units[0].envelope.hierarchy_level, 1);
        assert_eq!(
            doc_ast.units[0].envelope.valid_window.to,
            Some(CalendarDate::new(2030, 12, 31).unwrap())
        );
        assert_eq!(doc_ast.units[1].coord.3.as_deref(), Some("1"));
        assert_eq!(doc_ast.units[2].coord.4.as_deref(), Some("가"));
        assert_eq!(doc_ast.units[3].coord.1, "제2조의2");
        assert_eq!(doc_ast.units[3].envelope.lifecycle, Lifecycle::Deleted);
        assert!(!doc_ast.units[3].envelope.norm_semantic_enabled);

        let stream_path = tmp.join("sample.ast.jsonl");
        let cons_ok = Conservation {
            input: 1,
            ok: 1,
            failed: 0,
            skipped: 0,
        };
        emit_ast_v1_stream(&stream_path, &doc_ast.units, &cons_ok).expect("emit ok");
        let (hdr, loaded) = verify_ast_v1_stream(&stream_path).expect("verify ok");
        assert_eq!(hdr.expected_rows, 5);
        assert_eq!(loaded, doc_ast.units);

        // Negative control 1: 불가능한 달력 날짜(2026-02-30) 거부 (INV-06)
        let mut bad_date_law = sample_law();
        bad_date_law.effective = "20260230".to_string();
        assert!(
            law_to_ast_v1(&bad_date_law, None).is_err(),
            "20260230 invalid calendar date must fail"
        );

        // Negative control 2: 역전된 시효 구간(to < from) 거부 (INV-04)
        let mut rev_window_law = sample_law();
        rev_window_law.expiry.targets[0].expires = [2025, 12, 31];
        assert!(
            law_to_ast_v1(&rev_window_law, None).is_err(),
            "valid_window.to < from must fail"
        );

        // Negative control 3: 공허 0건 스트림 방출 거부 (INV-03)
        let empty_path = tmp.join("empty.ast.jsonl");
        assert!(
            emit_ast_v1_stream(&empty_path, &[], &cons_ok).is_err(),
            "vacuous 0-unit stream must fail"
        );

        // Negative control 4: 보존 등식 불일치(input != ok + failed + skipped) 거부 (INV-02)
        let bad_cons = Conservation {
            input: 2,
            ok: 1,
            failed: 0,
            skipped: 0,
        };
        assert!(
            emit_ast_v1_stream(&empty_path, &doc_ast.units, &bad_cons).is_err(),
            "conservation mismatch must fail"
        );

        // Negative control 5: 잘린 JSONL 스트림(expected_rows 불일치) 거부
        let truncated_path = tmp.join("truncated.ast.jsonl");
        let full_text = std::fs::read_to_string(&stream_path).unwrap();
        let two_lines: String = full_text.lines().take(2).map(|l| format!("{l}\n")).collect();
        std::fs::write(&truncated_path, two_lines).unwrap();
        assert!(
            verify_ast_v1_stream(&truncated_path).is_err(),
            "truncated stream must fail verification"
        );

        // Negative control 6: 미등록 필드(deny_unknown_fields) 거부 (INV-01)
        let unknown_path = tmp.join("unknown.ast.jsonl");
        let polluted = concat!(
            "{\"schema_id\": \"klaw.spec.v1.ast\", \"producer\": \"klaw-xml\", \"expected_rows\": 1}\n",
            "{\"coord\": [{\"corpus\": \"law\", \"raw_id\": \"001706\", \"mst\": \"253527\", \"eff_date\": \"2026-01-01\"}, \"제1조\", 1, null, null], \"heading\": \"목적\", \"text\": \"본문\", \"unexpected\": true, \"envelope\": {\"lifecycle\": \"live\", \"doc_role\": \"primary_norm\", \"hierarchy_level\": 2, \"norm_semantic_enabled\": true, \"is_context_skeleton\": false, \"valid_window\": {\"from\": \"2026-01-01\", \"to\": null}}}\n"
        );
        std::fs::write(&unknown_path, polluted).unwrap();
        assert!(
            verify_ast_v1_stream(&unknown_path).is_err(),
            "unknown field in AstUnit must be rejected"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn issue8_preserves_direct_item_leadin_ctx_skeleton_hierarchy_and_section_coords() {
        let xml = r#"<법령>
            <자치법규기본정보>
                <자치법규ID>2011223</자치법규ID>
                <자치법규명>서울특별시 예시 조례</자치법규명>
                <자치법규종류>C0001</자치법규종류>
                <시행일자>２０２６０１０１</시행일자>
                <지자체기관명>서울특별시</지자체기관명>
            </자치법규기본정보>
            <조문>
                <조문단위>
                    <조문번호>1</조문번호>
                    <조문여부>조문</조문여부>
                    <조문제목>정의</조문제목>
                    <조문내용>제1조(정의) 이 조례에서 사용하는 용어의 뜻은 다음 각 호와 같다.</조문내용>
                    <호>
                        <호번호>1.</호번호>
                        <호내용>1. 첫째 호</호내용>
                        <목><목번호>가.</목번호><목내용>가. 첫째 목</목내용></목>
                    </호>
                </조문단위>
                <조문단위>
                    <조문번호>2</조문번호>
                    <조문여부>조문</조문여부>
                    <조문제목>절차</조문제목>
                    <조문내용>제2조(절차)</조문내용>
                    <항>
                        <항번호>①</항번호>
                        <항내용>① 시장은 다음 각 호의 절차를 따른다.</항내용>
                        <호><호번호>1.</호번호><호내용>1. 사전 통지</호내용></호>
                    </항>
                </조문단위>
            </조문>
        </법령>"#;

        // 1) 일반 파싱: 직속 호 앞 도입부 본문 보존 + C0001 자치법규 분류 + 위계 5 + 전각 시행일자 파싱
        let full = parse_law_bytes("900101.xml", xml.as_bytes(), false, None, false).unwrap();
        let full_ast = law_to_ast_v1(&full, None).unwrap();
        assert_eq!(full_ast.doc_uid.corpus, CorpusKind::LocalOrdinance);
        assert_eq!(
            full_ast.doc_uid.eff_date,
            CalendarDate::new(2026, 1, 1).unwrap()
        );
        assert_eq!(full_ast.units.len(), 5);
        assert_eq!(full_ast.units[0].coord.1, "제1조");
        assert_eq!(full_ast.units[0].coord.2, None);
        assert_eq!(full_ast.units[0].coord.3, None);
        assert!(full_ast.units[0]
            .text
            .contains("이 조례에서 사용하는 용어의 뜻은 다음 각 호와 같다."));
        assert_eq!(full_ast.units[0].envelope.hierarchy_level, 5);
        assert_eq!(full_ast.units[1].coord.2, None);
        assert_eq!(full_ast.units[1].coord.3.as_deref(), Some("1"));
        assert_eq!(full_ast.units[2].coord.4.as_deref(), Some("가"));
        assert_eq!(full_ast.units[3].coord.1, "제2조");
        assert_eq!(full_ast.units[3].coord.2, Some(1));
        assert_eq!(full_ast.units[4].coord.2, Some(1));
        assert_eq!(full_ast.units[4].coord.3.as_deref(), Some("1"));

        // 2) --ctx 문맥 골격 모드: 본문이 비워져도 하위 호·목을 가진 항(제2조제1항)과 호(제1조제1호)가 탈락하지 않는다.
        let ctx = parse_law_bytes("900101.xml", xml.as_bytes(), true, None, false).unwrap();
        let ctx_ast = law_to_ast_v1(&ctx, None).unwrap();
        // 제1조(루트 골격 + 직속 호1 + 목가 = 3단위) + 제2조(항1 + 호1 = 2단위) = 5단위
        assert_eq!(ctx_ast.units.len(), 5);
        assert!(ctx_ast
            .units
            .iter()
            .any(|u| u.coord.1 == "제1조" && u.coord.2.is_none() && u.coord.3.is_none()));
        assert!(ctx_ast.units.iter().all(|u| u.envelope.is_context_skeleton));
        assert!(ctx_ast
            .units
            .iter()
            .any(|u| u.coord.1 == "제2조" && u.coord.2 == Some(1) && u.coord.3.is_none()));
        assert!(ctx_ast
            .units
            .iter()
            .any(|u| u.coord.1 == "제1조" && u.coord.3.as_deref() == Some("1") && u.coord.4.is_none()));

        // 3) 비법령 다중 섹션 및 조약 부속서 좌표 무충돌 확인
        assert_ne!(
            format_art_code(&Int::Small(15 * kdocs::SEC + 1)),
            format_art_code(&Int::Small(15 * kdocs::SEC + 2))
        );
        assert_eq!(
            format_art_code_for_doc(&Int::Small(1_001_000), Some("trty")),
            "부속서1:제1조"
        );

        // 4) 빈 줄 및 손상 UnitCoord(ParaNo=0, 상위 호 없는 목) 엄격 거부 확인
        let blank_line_stream = concat!(
            "{\"schema_id\":\"klaw.spec.v1.ast\",\"producer\":\"klaw-xml\",\"expected_rows\":1}\n",
            "\n",
            "{\"coord\":[{\"corpus\":\"law\",\"raw_id\":\"001706\",\"mst\":\"253527\",\"eff_date\":\"2026-01-01\"},\"제1조\",1,null,null],\"heading\":null,\"text\":\"본문\",\"envelope\":{\"lifecycle\":\"live\",\"doc_role\":\"primary_norm\",\"hierarchy_level\":1,\"norm_semantic_enabled\":true,\"is_context_skeleton\":false,\"valid_window\":{\"from\":\"2026-01-01\",\"to\":null}}}\n"
        );
        assert!(verify_ast_v1_reader(BufReader::new(blank_line_stream.as_bytes())).is_err());

        let zero_para_stream = concat!(
            "{\"schema_id\":\"klaw.spec.v1.ast\",\"producer\":\"klaw-xml\",\"expected_rows\":1}\n",
            "{\"coord\":[{\"corpus\":\"law\",\"raw_id\":\"001706\",\"mst\":\"253527\",\"eff_date\":\"2026-01-01\"},\"제1조\",0,null,null],\"heading\":null,\"text\":\"본문\",\"envelope\":{\"lifecycle\":\"live\",\"doc_role\":\"primary_norm\",\"hierarchy_level\":1,\"norm_semantic_enabled\":true,\"is_context_skeleton\":false,\"valid_window\":{\"from\":\"2026-01-01\",\"to\":null}}}\n"
        );
        assert!(verify_ast_v1_reader(BufReader::new(zero_para_stream.as_bytes())).is_err());

        let orphan_sub_stream = concat!(
            "{\"schema_id\":\"klaw.spec.v1.ast\",\"producer\":\"klaw-xml\",\"expected_rows\":1}\n",
            "{\"coord\":[{\"corpus\":\"law\",\"raw_id\":\"001706\",\"mst\":\"253527\",\"eff_date\":\"2026-01-01\"},\"제1조\",1,null,\"가\"],\"heading\":null,\"text\":\"본문\",\"envelope\":{\"lifecycle\":\"live\",\"doc_role\":\"primary_norm\",\"hierarchy_level\":1,\"norm_semantic_enabled\":true,\"is_context_skeleton\":false,\"valid_window\":{\"from\":\"2026-01-01\",\"to\":null}}}\n"
        );
        assert!(verify_ast_v1_reader(BufReader::new(orphan_sub_stream.as_bytes())).is_err());
    }
    #[test]
    fn review_controls_section_title_dup_coord_date_asof_and_roles() {
        // B1: no_sem section whose text is its own title must not duplicate.
        let mut law = sample_law();
        law.addendum = String::new();
        law.articles.truncate(1);
        law.articles[0].title = "용어정의".to_string();
        law.articles[0].text = "용어정의".to_string();
        law.articles[0].no_sem = true;
        let ast = law_to_ast_v1(&law, None).unwrap();
        assert!(
            ast.units.iter().all(|u| u.coord.2.is_some() || u.coord.3.is_some()),
            "title-only root duplicated: {:?}",
            ast.units.iter().map(|u| &u.coord).collect::<Vec<_>>()
        );

        // B2: duplicate UnitCoord rejected at emit and verify boundaries.
        let dup = vec![ast.units[0].clone(), ast.units[0].clone()];
        let cons = Conservation { input: 1, ok: 1, failed: 0, skipped: 0 };
        let mut buf: Vec<u8> = Vec::new();
        assert!(write_ast_v1_writer(&mut buf, &dup, &cons).is_err());
        let mut stream = String::new();
        stream.push_str("{\"schema_id\":\"klaw.spec.v1.ast\",\"producer\":\"klaw-xml\",\"expected_rows\":2}\n");
        let row = serde_json::to_string(&ast.units[0]).unwrap();
        stream.push_str(&row);
        stream.push('\n');
        stream.push_str(&row);
        stream.push('\n');
        assert!(verify_ast_v1_reader(BufReader::new(stream.as_bytes())).is_err());
        // Positive: section/annex/#2 ArtCodes verify cleanly.
        for art in ["구조문:1", "부속서1:제1조", "제1조#2", "별표:1000"] {
            let mut u = ast.units[0].clone();
            u.coord.1 = art.to_string();
            let mut s = String::from(
                "{\"schema_id\":\"klaw.spec.v1.ast\",\"producer\":\"klaw-xml\",\"expected_rows\":1}\n",
            );
            s.push_str(&serde_json::to_string(&u).unwrap());
            s.push('\n');
            assert!(
                verify_ast_v1_reader(BufReader::new(s.as_bytes())).is_ok(),
                "ArtCode {art} must verify"
            );
        }

        // Date boundaries: fractional/timezone/fullwidth accepted, bad tz rejected.
        assert_eq!(
            parse_calendar_date_flexible("2026-01-01T09:00:00.123+09:00").unwrap(),
            CalendarDate::new(2026, 1, 1).unwrap()
        );
        assert_eq!(
            parse_calendar_date_flexible("２０２６－０１－０１").unwrap(),
            CalendarDate::new(2026, 1, 1).unwrap()
        );
        assert!(parse_calendar_date_flexible("2026-01-01T09:00:00+99:00").is_err());
        assert!(parse_calendar_date_flexible("2026-01-01T25:00:00Z").is_err());

        // as_of decides lifecycle for historical/upcoming editions.
        let mut old = sample_law();
        old.old_version = Some(true);
        old.expiry.targets.clear();
        let ast = law_to_ast_v1_with_as_of(
            &old,
            None,
            Some(CalendarDate::new(2026, 6, 1).unwrap()),
        )
        .unwrap();
        assert_eq!(ast.units[0].envelope.lifecycle, Lifecycle::Live);
        let ast = law_to_ast_v1(&old, None).unwrap();
        assert_eq!(ast.units[0].envelope.lifecycle, Lifecycle::Expired);

        // AuxComparison never enables norm semantics; unknown doc rejected;
        // corpus hint conflicting with explicit level rejected.
        let mut aux = sample_law();
        aux.doc = Some("licbyl".to_string());
        let ast = law_to_ast_v1(&aux, None).unwrap();
        assert_eq!(ast.units[0].envelope.doc_role, DocRole::AuxComparison);
        assert!(!ast.units[0].envelope.norm_semantic_enabled);
        let mut unknown = sample_law();
        unknown.doc = Some("no_such_kind".to_string());
        assert!(law_to_ast_v1(&unknown, None).is_err());
        let mut mismatch = sample_law();
        mismatch.level = Some(5);
        assert!(law_to_ast_v1(&mismatch, Some(CorpusKind::Law)).is_err());
        assert!(law_to_ast_v1(&mismatch, Some(CorpusKind::LocalOrdinance)).is_ok());
    }

    #[test]
    fn coord_key_handles_pipe_delimiter_and_tz_offset_cap() {
        let mut law = sample_law();
        law.addendum = String::new();
        let ast = law_to_ast_v1(&law, None).unwrap();
        let mut u1 = ast.units[0].clone();
        u1.coord.0.raw_id = "x|y".to_string();
        u1.coord.0.mst = "z".to_string();
        let mut u2 = u1.clone();
        u2.coord.0.raw_id = "x".to_string();
        u2.coord.0.mst = "y|z".to_string();
        let mut s = String::from(
            "{\"schema_id\":\"klaw.spec.v1.ast\",\"producer\":\"klaw-xml\",\"expected_rows\":2}\n",
        );
        s.push_str(&serde_json::to_string(&u1).unwrap());
        s.push('\n');
        s.push_str(&serde_json::to_string(&u2).unwrap());
        s.push('\n');
        assert!(verify_ast_v1_reader(BufReader::new(s.as_bytes())).is_ok());

        // True duplicate with pipe still rejected (negative control, INV-10).
        let mut s_dup = String::from(
            "{\"schema_id\":\"klaw.spec.v1.ast\",\"producer\":\"klaw-xml\",\"expected_rows\":2}\n",
        );
        s_dup.push_str(&serde_json::to_string(&u1).unwrap());
        s_dup.push('\n');
        s_dup.push_str(&serde_json::to_string(&u1).unwrap());
        s_dup.push('\n');
        assert!(verify_ast_v1_reader(BufReader::new(s_dup.as_bytes())).is_err());

        // +14:00 and +0900 are valid; +14:59 exceeds the real UTC offset range.
        assert!(parse_calendar_date_flexible("2026-01-01T09:00:00+14:00").is_ok());
        assert!(parse_calendar_date_flexible("2026-01-01T09:00:00+0900").is_ok());
        assert!(parse_calendar_date_flexible("2026-01-01T09:00:00+14:59").is_err());
        let err = parse_calendar_date_flexible("not-a-date").unwrap_err();
        assert!(err.contains("ISO timestamp"));
    }

    #[test]
    fn m2_sec19_20_and_unmapped_ge21_fallback_parity_inv10() {
        const CANON_SECS: [(i64, &str); 20] = [
            (1, "주문"),
            (2, "판결요지"),
            (3, "결정요지"),
            (4, "재결요지"),
            (5, "회답"),
            (6, "별표"),
            (7, "서식"),
            (8, "부록"),
            (9, "구조문"),
            (10, "신조문"),
            (11, "삼단비교"),
            (12, "위임정보"),
            (13, "관련법령"),
            (14, "체계도"),
            (15, "용어정의"),
            (16, "용어연계"),
            (17, "목록"),
            (18, "판시사항"),
            (19, "이유"),
            (20, "전문"),
        ];

        // 양성 대조(INV-10): 1..=20 전수 섹션(이유·전문 포함)과 하위 순번 상한 보존
        for (k, expected) in CANON_SECS {
            assert_eq!(kdocs::try_sec_name_of(k), Some(expected));
            let base = k * kdocs::SEC;
            assert_eq!(format_art_code(&Int::Small(base)), expected);
            assert_eq!(format_art_code(&Int::Small(base + 1)), format!("{expected}:1"));
            assert_eq!(
                format_art_code(&Int::Small(base + 99_999_999)),
                format!("{expected}:99999999")
            );
        }

        // 음성 대조(INV-10): 미매핑 섹션(<=0, >=21, 99, 190-접두)은 "부록"으로 오분류되지 않고 조문 폴백으로 떨어진다.
        for unmapped in [i64::MIN, -1, 0, 21, 22, 99, 190, i64::MAX] {
            assert_eq!(kdocs::try_sec_name_of(unmapped), None, "sec={unmapped}");
        }
        assert_eq!(format_art_code(&Int::Small(99_999_000)), "제99999조");
        assert_eq!(format_art_code(&Int::Small(2_100_000_000)), "제2100000조");
        assert_eq!(format_art_code(&Int::Small(2_100_000_002)), "제2100000조의2");
        assert_eq!(format_art_code(&Int::Small(9_900_000_000)), "제9900000조");
        assert_eq!(format_art_code(&Int::Small(19_000_000_000)), "제19000000조");

        // 조약(trty): 본문(< 1_000_000)은 조문 좌표를 유지하고, 부속서 번호가 100 이상(>= SEC)이어도 일반 섹션(1=주문)에 가로채이지 않는다.
        assert_eq!(
            format_art_code_for_doc(&Int::Small(999_000), Some("trty")),
            "제999조"
        );
        assert_eq!(
            format_art_code_for_doc(&Int::Small(1_001_000), Some("trty")),
            "부속서1:제1조"
        );
        assert_eq!(
            format_art_code_for_doc(&Int::Small(100_001_000), Some("trty")),
            "부속서100:제1조"
        );
        assert_eq!(
            format_art_code_for_doc(&Int::Small(2_100_000_001), Some("prec")),
            "제2100000조의1"
        );

        // 엔드투엔드 AST 방출·검증 대조: 진짜 부록(8*SEC)과 미매핑 21*SEC가 공존할 때 "부록#2" 충돌 없이 분리된다.
        let mut case_law = sample_law();
        case_law.doc = Some("prec".to_string());
        case_law.level = Some(kdocs::CASE_LEVEL);
        case_law.addendum = String::new();
        let mk_sec_art = |code: i64, text: &str, no_sem: bool| crate::Art {
            code: Int::Small(code),
            title: String::new(),
            text: String::new(),
            deleted: false,
            paras: vec![crate::Para {
                no: Int::Small(1),
                text: text.to_string(),
                items: vec![],
                deleted: false,
            }],
            effective: Some(String::new()),
            note_date: None,
            note_detc: vec![],
            fine_text: None,
            no_sem,
            no_sem_paras: false,
            own_name: None,
        };
        case_law.articles = vec![
            mk_sec_art(8 * kdocs::SEC, "별첨 부록 문단.", false),
            mk_sec_art(19 * kdocs::SEC, "상고이유 판단 문단.", true),
            mk_sec_art(20 * kdocs::SEC, "전문 보존 문단.", true),
            mk_sec_art(21 * kdocs::SEC, "미매핑 상위 코드 폴백 문단.", false),
        ];
        let ast = law_to_ast_v1(&case_law, None).unwrap();
        let coords: Vec<(&str, bool)> = ast
            .units
            .iter()
            .map(|u| (u.coord.1.as_str(), u.envelope.norm_semantic_enabled))
            .collect();
        assert_eq!(
            coords,
            vec![
                ("부록", true),
                ("이유", false),
                ("전문", false),
                ("제2100000조", true),
            ]
        );
        let mut wire = Vec::new();
        write_ast_v1_writer(
            &mut wire,
            &ast.units,
            &Conservation {
                input: 1,
                ok: 1,
                failed: 0,
                skipped: 0,
            },
        )
        .unwrap();
        assert!(verify_ast_v1_reader(BufReader::new(wire.as_slice())).is_ok());
    }

}
