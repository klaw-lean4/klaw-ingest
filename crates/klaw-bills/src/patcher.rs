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

fn kor_date_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d{4})년\s*(\d{1,2})월\s*(\d{1,2})일").unwrap())
}

fn parse_korean_date(text: &str) -> Option<CalendarDate> {
    let caps = kor_date_re().captures(text)?;
    let year: u16 = caps.get(1)?.as_str().parse().ok()?;
    let month: u8 = caps.get(2)?.as_str().parse().ok()?;
    let day: u8 = caps.get(3)?.as_str().parse().ok()?;
    CalendarDate::new(year, month, day).ok()
}

/// Parses partial-amendment directives and `부칙` transitional clauses from bill body text.
pub fn parse_partial_amend_ops(
    doc: &DocUid,
    body: &str,
    default_effective_date: CalendarDate,
) -> Vec<PartialAmendOp> {
    let mut ops = Vec::new();
    let lines: Vec<&str> = body.lines().collect();
    let mut idx = 0;
    let mut in_addendum = false;
    let mut addendum_eff_date: Option<CalendarDate> = Some(default_effective_date);

    while idx < lines.len() {
        let line = lines[idx].trim();
        if line.is_empty() {
            idx += 1;
            continue;
        }

        if line == "부칙" || line.starts_with("부 칙") || line.starts_with("부칙 <") {
            in_addendum = true;
            idx += 1;
            continue;
        }

        if in_addendum {
            if let Some(d) = parse_korean_date(line) {
                addendum_eff_date = Some(d);
            }
            if line.contains("경과조치")
                || line.contains("적용례")
                || line.contains("이 법 시행 당시")
                || line.contains("종전의 규정")
            {
                let target = UnitCoord(doc.clone(), "부칙".to_string(), None, None, None);
                ops.push(PartialAmendOp::TransitionalCondition {
                    target,
                    condition_text: line.to_string(),
                    effective_from: addendum_eff_date,
                });
            }
            idx += 1;
            continue;
        }

        if let Some(caps) = replace_re().captures(line) {
            if let Some(target) = parse_unit_coord(doc, &caps[1]) {
                ops.push(PartialAmendOp::ReplaceSpan {
                    target,
                    old_span: caps[2].to_string(),
                    new_span: caps[3].to_string(),
                });
            }
            idx += 1;
            continue;
        }

        if let Some(caps) = insert_re().captures(line) {
            if let Some(target) = parse_unit_coord(doc, &caps[1]) {
                let inline_text = caps[2].trim();
                let mut inserted = if !inline_text.is_empty() {
                    inline_text.to_string()
                } else {
                    String::new()
                };
                // Collect subsequent indented or body lines until next directive/blank/addendum
                let mut next_idx = idx + 1;
                while next_idx < lines.len() {
                    let next_raw = lines[next_idx];
                    let next_trimmed = next_raw.trim();
                    if next_trimmed.is_empty()
                        || next_trimmed == "부칙"
                        || next_trimmed.starts_with("부 칙")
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
                ops.push(PartialAmendOp::InsertUnit {
                    target,
                    text: inserted,
                });
                idx = next_idx;
                continue;
            }
        }

        if let Some(caps) = delete_re().captures(line) {
            if let Some(target) = parse_unit_coord(doc, &caps[1]) {
                ops.push(PartialAmendOp::DeleteUnit { target });
            }
            idx += 1;
            continue;
        }

        if let Some(caps) = renumber_re().captures(line) {
            if let (Some(from), Some(to)) = (
                parse_unit_coord(doc, &caps[1]),
                parse_unit_coord(doc, &caps[2]),
            ) {
                ops.push(PartialAmendOp::RenumberUnit { from, to });
            }
            idx += 1;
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
