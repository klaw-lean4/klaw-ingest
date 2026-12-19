//! `klaw.spec.v1.ast` 정규 타입 변환·직렬화·검증 모듈 (`klaw-ingest#2`).
//!
//! `klaw_xml::Law` 원문 파싱 결과를 `klaw-spec@v0.1.0` 의 정규 계약
//! (`DocUid`, `UnitCoord`, `ScopeEnvelope`, `AstUnit`, `StreamHeader`, `Conservation`)으로
//! 변환하고 원자적 임시 파일 교체(`AtomicFileSink`)로 JSONL 스트림을 방출·검증한다.

use crate::kdocs;
use crate::py::Int;
use crate::Law;
use klaw_spec::{
    AstUnit, CalendarDate, Conservation, CorpusKind, DocRole, DocUid, Lifecycle, ScopeEnvelope,
    StreamHeader, UnitCoord, ValidWindow,
};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;

pub const AST_V1_SCHEMA_ID: &str = "klaw.spec.v1.ast";
pub const AST_V1_PRODUCER: &str = "klaw-xml";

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

/// `YYYYMMDD` 또는 `YYYY-MM-DD` 문자열을 엄격한 그레고리력 `CalendarDate` 로 변환한다.
pub fn parse_calendar_date_flexible(raw: &str) -> Result<CalendarDate, String> {
    let s = raw.trim();
    if s.len() == 10 && s.as_bytes()[4] == b'-' && s.as_bytes()[7] == b'-' {
        return CalendarDate::parse(s).map_err(|e| e.to_string());
    }
    if s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit()) {
        let y: u16 = s[0..4]
            .parse()
            .map_err(|_| format!("invalid year in `{s}`"))?;
        let m: u8 = s[4..6]
            .parse()
            .map_err(|_| format!("invalid month in `{s}`"))?;
        let d: u8 = s[6..8]
            .parse()
            .map_err(|_| format!("invalid day in `{s}`"))?;
        return CalendarDate::new(y, m, d).map_err(|e| e.to_string());
    }
    Err(format!(
        "expected YYYYMMDD or YYYY-MM-DD calendar date, got `{s}`"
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
            "admbyl" | "admrulOldAndNew" => CorpusKind::AdminRule,
            "ordinbyl" | "lnkOrd" => CorpusKind::LocalOrdinance,
            d if kdocs::is_case_kind(d) => CorpusKind::Interpretation,
            _ => CorpusKind::Law,
        };
    }
    let k = law.kind.as_str();
    if k.contains("조례") || k.contains("자치") || k.contains("교육규칙") {
        CorpusKind::LocalOrdinance
    } else if k.contains("훈령")
        || k.contains("예규")
        || k.contains("고시")
        || k.contains("공고")
        || k.contains("지침")
        || k.contains("행정규칙")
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
        if kdocs::is_aux_kind(doc) {
            return DocRole::AuxComparison;
        }
    } else if law.old_version == Some(true) {
        return DocRole::HistoricalEdition;
    }
    DocRole::PrimaryNorm
}

/// 법령 위계 수준(`0..=9`)을 결정한다.
pub fn infer_hierarchy_level(law: &Law, corpus: CorpusKind) -> Result<u8, String> {
    if let Some(lv) = law.level {
        if !(0..=9).contains(&lv) {
            return Err(format!("law.level out of range 0..=9: {lv}"));
        }
        return Ok(lv as u8);
    }
    let k = law.kind.as_str();
    let lv = if k.contains("헌법") {
        1
    } else if k.contains("법률") || corpus == CorpusKind::Treaty {
        2
    } else if k.contains("대통령령") || k.contains("긴급명령") {
        3
    } else if k.contains("총리령") || k.contains("부령") || k.contains("규칙") && corpus == CorpusKind::Law {
        4
    } else if corpus == CorpusKind::AdminRule {
        5
    } else if corpus == CorpusKind::LocalOrdinance {
        if k.contains("조례") {
            6
        } else {
            7
        }
    } else if matches!(
        corpus,
        CorpusKind::Precedent | CorpusKind::ConstitutionalDecision | CorpusKind::Interpretation
    ) {
        9
    } else {
        2
    };
    Ok(lv)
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

/// `Int` 조문 코드(`no * 1000 + branch`)를 정규 `ArtCode` (`제1조`, `제10조의2` 등)로 변환한다.
pub fn format_art_code(code: &Int) -> String {
    match code {
        Int::Small(v) => {
            if *v <= 0 {
                return "제0조".to_string();
            }
            if *v >= kdocs::SEC {
                let sec = *v / kdocs::SEC;
                let sub = (*v % kdocs::SEC) / 1000;
                return if sub == 0 {
                    format!("섹션{sec}")
                } else {
                    format!("섹션{sec}의{sub}")
                };
            }
            let no = *v / 1000;
            let br = *v % 1000;
            if br == 0 {
                format!("제{no}조")
            } else {
                format!("제{no}조의{br}")
            }
        }
        Int::Big(s) => {
            if s.len() <= 3 {
                format!("제0조의{}", s.trim_start_matches('0'))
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

fn find_expiry_date(
    law: &Law,
    art: &Int,
    para: Option<&Int>,
    item: Option<&Int>,
) -> Result<Option<CalendarDate>, String> {
    let zero = Int::Small(0);
    let p_code = para.unwrap_or(&zero);
    let i_code = item.unwrap_or(&zero);
    for t in &law.expiry.targets {
        let art_match = &t.art == art;
        let para_match = t.para.is_zero() || &t.para == p_code;
        let item_match = t.item.is_zero() || &t.item == i_code;
        if art_match && para_match && item_match {
            let [y, m, d] = t.expires;
            let y16 = u16::try_from(y)
                .map_err(|_| format!("expiry year out of u16 range: {y}"))?;
            let m8 = u8::try_from(m)
                .map_err(|_| format!("expiry month out of u8 range: {m}"))?;
            let d8 = u8::try_from(d)
                .map_err(|_| format!("expiry day out of u8 range: {d}"))?;
            let dt = CalendarDate::new(y16, m8, d8).map_err(|e| e.to_string())?;
            return Ok(Some(dt));
        }
    }
    Ok(None)
}

fn build_envelope(
    law: &Law,
    doc_role: DocRole,
    hierarchy_level: u8,
    base_from: CalendarDate,
    art_eff_override: Option<&str>,
    art_no_sem: bool,
    deleted: bool,
    expiry_to: Option<CalendarDate>,
) -> Result<ScopeEnvelope, String> {
    let from = match art_eff_override.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => parse_calendar_date_flexible(raw)?,
        None => base_from,
    };
    let lifecycle = if deleted {
        Lifecycle::Deleted
    } else if law.old_version == Some(true) {
        Lifecycle::Expired
    } else if let Some(to) = expiry_to {
        if to < from {
            return Err(format!(
                "valid_window.to ({to}) precedes valid_window.from ({from}) in document `{}`",
                law.id
            ));
        }
        Lifecycle::Live
    } else if law.doc.as_deref() == Some("eflaw_upcoming") || from.year() == 9999 {
        Lifecycle::Future
    } else {
        Lifecycle::Live
    };

    let norm_semantic_enabled = !law.context
        && !art_no_sem
        && !deleted
        && matches!(doc_role, DocRole::PrimaryNorm);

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
    let raw_id = law.id.trim();
    if raw_id.is_empty() {
        return Err(format!(
            "cannot build DocUid with empty raw_id (file=`{}`)",
            law.file
        ));
    }
    let corpus = infer_corpus_kind(law, corpus_hint);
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

    for art in &law.articles {
        let art_code = format_art_code(&art.code);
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
            )?;
            units.push(AstUnit {
                coord: UnitCoord(doc_uid.clone(), art_code, None, None, None),
                heading: heading_opt,
                text: art.text.clone(),
                envelope: env,
            });
            continue;
        }

        let mut heading_attached = false;
        for para in &art.paras {
            let para_no = format_para_no(&para.no);
            let para_deleted = art.deleted || para.deleted;
            if !para.text.is_empty() || para.items.is_empty() {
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
                )?;
                let unit_heading = if !heading_attached {
                    heading_attached = true;
                    heading_opt.clone()
                } else {
                    None
                };
                units.push(AstUnit {
                    coord: UnitCoord(doc_uid.clone(), art_code.clone(), para_no, None, None),
                    heading: unit_heading,
                    text: para.text.clone(),
                    envelope: env,
                });
            }

            for (item_idx, item) in para.items.iter().enumerate() {
                let item_code = format_item_code(&item.no, item_idx);
                let item_deleted = para_deleted || item.deleted;
                if !item.text.is_empty() || item.subs.is_empty() {
                    let expiry_to =
                        find_expiry_date(law, &art.code, Some(&para.no), Some(&item.no))?;
                    let env = build_envelope(
                        law,
                        doc_role,
                        hierarchy_level,
                        eff_date,
                        art_eff,
                        art.no_sem,
                        item_deleted,
                        expiry_to,
                    )?;
                    let unit_heading = if !heading_attached {
                        heading_attached = true;
                        heading_opt.clone()
                    } else {
                        None
                    };
                    units.push(AstUnit {
                        coord: UnitCoord(
                            doc_uid.clone(),
                            art_code.clone(),
                            para_no,
                            Some(item_code.clone()),
                            None,
                        ),
                        heading: unit_heading,
                        text: item.text.clone(),
                        envelope: env,
                    });
                }

                for (sub_idx, sub) in item.subs.iter().enumerate() {
                    let sub_code = format_sub_code(&sub.no, sub_idx);
                    let sub_deleted = item_deleted || sub.deleted;
                    let expiry_to =
                        find_expiry_date(law, &art.code, Some(&para.no), Some(&item.no))?;
                    let env = build_envelope(
                        law,
                        doc_role,
                        hierarchy_level,
                        eff_date,
                        art_eff,
                        art.no_sem,
                        sub_deleted,
                        expiry_to,
                    )?;
                    units.push(AstUnit {
                        coord: UnitCoord(
                            doc_uid.clone(),
                            art_code.clone(),
                            para_no,
                            Some(item_code.clone()),
                            Some(sub_code),
                        ),
                        heading: None,
                        text: sub.text.clone(),
                        envelope: env,
                    });
                }
            }
        }
    }

    if units.is_empty() && !law.addendum.trim().is_empty() {
        let env = build_envelope(
            law,
            doc_role,
            hierarchy_level,
            eff_date,
            None,
            false,
            false,
            None,
        )?;
        units.push(AstUnit {
            coord: UnitCoord(doc_uid.clone(), "부칙".to_string(), None, None, None),
            heading: Some("부칙".to_string()),
            text: law.addendum.clone(),
            envelope: env,
        });
    }

    Ok(LegalDocumentAst {
        doc_uid,
        title: law.name.clone(),
        units,
    })
}

/// `StreamHeader` + `AstUnit` JSONL 스트림을 원자적 임시 파일 교체(`AtomicFileSink`)로 기록한다.
pub fn emit_ast_v1_stream(
    out_path: &Path,
    units: &[AstUnit],
    conservation: &Conservation,
) -> Result<StreamHeader, String> {
    conservation.validate().map_err(|e| e.to_string())?;
    if units.is_empty() {
        return Err("refusing to emit vacuous 0-unit klaw.spec.v1.ast stream (INV-03)".into());
    }
    for (idx, u) in units.iter().enumerate() {
        u.envelope
            .validate()
            .map_err(|e| format!("unit #{idx} envelope invalid: {e}"))?;
    }

    if let Ok(meta) = std::fs::symlink_metadata(out_path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to overwrite symlink destination `{}`",
                out_path.display()
            ));
        }
    }

    let parent = out_path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create parent directory `{}`: {e}", parent.display()))?;
    }

    let file_name = out_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("ast.jsonl");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp_path);

    let header = StreamHeader {
        schema_id: AST_V1_SCHEMA_ID.to_string(),
        producer: AST_V1_PRODUCER.to_string(),
        expected_rows: units.len() as u64,
    };

    let write_res = (|| -> Result<(), String> {
        let f = std::fs::File::create(&tmp_path)
            .map_err(|e| format!("cannot create temp file `{}`: {e}", tmp_path.display()))?;
        let mut w = BufWriter::new(f);
        let h_line = serde_json::to_string(&header).map_err(|e| e.to_string())?;
        w.write_all(h_line.as_bytes()).map_err(|e| e.to_string())?;
        w.write_all(b"\n").map_err(|e| e.to_string())?;
        for u in units {
            let line = serde_json::to_string(u).map_err(|e| e.to_string())?;
            w.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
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

    std::fs::rename(&tmp_path, out_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp_path);
        format!(
            "atomic rename `{}` -> `{}` failed: {e}",
            tmp_path.display(),
            out_path.display()
        )
    })?;

    Ok(header)
}

/// `klaw.spec.v1.ast` JSONL 스트림의 헤더·스키마·건수 보존·알 수 없는 필드 거부를 검증한다.
pub fn verify_ast_v1_stream(path: &Path) -> Result<(StreamHeader, Vec<AstUnit>), String> {
    let f = std::fs::File::open(path)
        .map_err(|e| format!("cannot open `{}`: {e}", path.display()))?;
    let reader = BufReader::new(f);
    let mut lines = reader.lines();

    let first_line = loop {
        match lines.next() {
            Some(Ok(l)) if l.trim().is_empty() => continue,
            Some(Ok(l)) => break l,
            Some(Err(e)) => return Err(format!("read error in `{}`: {e}", path.display())),
            None => return Err(format!("empty stream `{}`: missing StreamHeader", path.display())),
        }
    };

    let header: StreamHeader = serde_json::from_str(&first_line)
        .map_err(|e| format!("invalid StreamHeader on line 1: {e}"))?;
    if header.schema_id != AST_V1_SCHEMA_ID {
        return Err(format!(
            "unexpected schema_id `{}` (expected `{AST_V1_SCHEMA_ID}`)",
            header.schema_id
        ));
    }
    if header.expected_rows == 0 {
        return Err("vacuous StreamHeader with expected_rows == 0 rejected (INV-03)".into());
    }

    let mut units = Vec::new();
    for (idx, line_res) in lines.enumerate() {
        let line_no = idx + 2;
        let line = line_res.map_err(|e| format!("line {line_no}: read error: {e}"))?;
        if line.trim().is_empty() {
            continue;
        }
        let unit: AstUnit = serde_json::from_str(&line)
            .map_err(|e| format!("line {line_no}: invalid AstUnit JSON: {e}"))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expiry::{Expiry, ExpirySkipped, ExpiryTarget};
    use crate::signals::{SigInfo, Signal};
    use crate::{write_law, Annex, Art, EffClause, EffValid, FineText, Item, Para, Sub};
    use std::collections::BTreeMap;

    fn sample_law() -> Law {
        let mut stats = BTreeMap::new();
        stats.insert("sections".to_string(), 2);
        Law {
            file: "snap/law/body/253527.xml".to_string(),
            sha256: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string(),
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
                    own_name: None,
                },
            ],
            amendment: String::new(),
            roundtrip_checked: 2,
            roundtrip_ok: 2,
            structure: "xml",
            eff_clause: Some(EffClause {
                prom: [2025, 12, 1],
                eff: [2026, 1, 1],
                form: Some("date"),
                n: None,
                unit: None,
                date: Some([2026, 1, 1]),
                proviso: Some(false),
                text: Some("이 법은 2026년 1월 1일부터 시행한다".to_string()),
                valid: Some(EffValid {
                    from: "시행".to_string(),
                    n: 5,
                    unit: "years",
                    text: "이 법은 시행한 날부터 5년간 효력을 가진다".to_string(),
                }),
            }),
            addendum: "부칙 <제20000호, 2025. 12. 1.> 이 법은 2026년 1월 1일부터 시행한다.".to_string(),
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
        // 빈 alias_text 와 false 인 context/annex_unsure 는 생략되어야 한다.
        assert!(!out.contains("\"alias_text\""));
        assert!(!out.contains("\"context\""));
        assert!(!out.contains("\"annex_unsure\""));
        // JSON 문법 적격성 검증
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

        // Positive control: 다계층 조·항·호·목 + 삭제 조문 + 시효 기한 변환 및 스트림 왕복
        let law = sample_law();
        let doc_ast = law_to_ast_v1(&law, None).expect("convert sample law");
        assert_eq!(doc_ast.doc_uid.corpus, CorpusKind::Law);
        assert_eq!(doc_ast.doc_uid.mst, "253527");
        assert_eq!(doc_ast.units.len(), 4);
        assert_eq!(doc_ast.units[0].coord.1, "제1조");
        assert_eq!(doc_ast.units[0].coord.2, Some(1));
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
        assert_eq!(hdr.expected_rows, 4);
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
}
