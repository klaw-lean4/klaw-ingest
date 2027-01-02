//! klaw-xml: `ksem/klawc.py` 의 `parse_law_xml` 을 Rust 로 옮긴 것.
//!
//! 같은 XML 을 넣으면 파이썬이 돌려주는 dict 와 키·키 순서·값·형(정수/참거짓/문자열)이
//! 모두 같은 JSON 을 낸다. 비교는 `compare.py` 가 한다.

pub mod ast_v1;
pub mod body_name;
mod dom;
pub mod expiry;
pub mod kdocs;
pub mod py;
mod pytables;
pub mod signals;

pub use body_name::body_file_name;
pub use kdocs::parse_doc_xml;

use py::{decimal_value, is_decimal, isdigit, mul1000_add, norm, prefix_chars, py_int, strip, Int};
use regex::Regex;
use dom::{Dom, El};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// 요소 중첩의 최대 깊이(엔티티 확장 합산 포함). roxmltree 재귀 경로에 들어가기 전
/// 깊이 상한을 재는 다른 크레이트(klaw-audit)가 같은 스캐너를 쓰게 공개한다(#15).
pub fn xml_nesting_depth(s: &str) -> usize {
    dom::nesting_depth(s)
}

// ------------------------------------------------------------ 상수 (klawc.py 와 같은 이름)

const CIRCLED: &str = "①②③④⑤⑥⑦⑧⑨⑩⑪⑫⑬⑭⑮⑯⑰⑱⑲⑳㉑㉒㉓㉔㉕㉖㉗㉘㉙㉚㉛㉜㉝㉞㉟㊱㊲㊳㊴㊵㊶㊷㊸㊹㊺㊻㊼㊽㊾㊿";
const GANADA: &str = "가나다라마바사아자차카타파하거너더러머버서어저처커터퍼허";
const INFO_TAGS: &[&str] = &["기본정보", "자치법규기본정보", "행정규칙기본정보"];
const ID_TAGS: &[&str] = &["법령ID", "자치법규ID", "행정규칙ID", "법령일련번호", "자치법규일련번호", "행정규칙일련번호"];
const NAME_TAGS: &[&str] = &["법령명_한글", "법령명한글", "자치법규명", "행정규칙명", "법령명"];
const KIND_TAGS: &[&str] = &["법종구분", "자치법규종류", "행정규칙종류", "법령구분명"];
const EFF_TAGS: &[&str] = &["시행일자", "시행일자_", "발령일자"];
const BODY_TAGS: &[&str] = &["조문내용", "조내용", "항내용", "호내용", "목내용"];

/// `CIRCLED.get(c, default)`
fn circled(c: &str, default: i64) -> i64 {
    let mut it = c.chars();
    if let (Some(ch), None) = (it.next(), it.next()) {
        if let Some(i) = CIRCLED.chars().position(|x| x == ch) {
            return i as i64 + 1;
        }
    }
    default
}

/// 목번호를 정수로 해석한다 (#632).
/// - 빈 문자열은 0(기존 "" -> 1 오인 제거)
/// - 선행 공백·여는 괄호 `(`, `（`, `[` 제거 뒤 원문자(①..㊿), 가나다, 숫자(`1)`, `(1)`, `1.`) 지원
fn parse_mok_no(raw: &str) -> i64 {
    let s = strip(raw).trim_start_matches(|c: char| matches!(c, '(' | '（' | '[') || py::is_space(c));
    let Some(first) = s.chars().next() else {
        return 0;
    };
    if let Some(i) = CIRCLED.chars().position(|x| x == first) {
        return i as i64 + 1;
    }
    if let Some(i) = GANADA.chars().position(|x| x == first) {
        return i as i64 + 1;
    }
    if py::is_decimal(first) {
        let mut v: i64 = 0;
        for c in s.chars() {
            if let Some(d) = py::decimal_value(c) {
                v = v.saturating_mul(10).saturating_add(d as i64);
            } else {
                break;
            }
        }
        return v;
    }
    0
}

/// 원문자 범위 [①-⑳㉑-㉟㊱-㊿] (PARA_SPLIT)
fn is_para_mark(c: char) -> bool {
    matches!(c, '\u{2460}'..='\u{2473}' | '\u{3251}'..='\u{325F}' | '\u{32B1}'..='\u{32BF}')
}

struct Rx {
    /// ART_SPLIT 의 앞보기 본문: 줄 첫머리에서 고정해 맞춘다
    art_split: Regex,
    /// 조문 인용으로 시작하는 본문 행 — 새 조가 아니다 (#581)
    art_citation_line: Regex,
    /// ITEM_SPLIT 의 앞보기 본문
    item_split: Regex,
    /// 평문 호 청크 안 줄머리 목(가. 나. …) 앞보기 본문
    mok_split: Regex,
    /// 날짜로 시작하는 본문 행 — 호가 아니다 (#581)
    date_line: Regex,
    para_item_head: Regex,
    art_text_head: Regex,
    item_no: Regex,
    item_lead_no: Regex,
    mok_lead_no: Regex,
    deleted: Regex,
    lead_circled: Regex,
    /// #318: `^\s*제\s*\d+\s*(편|장|절)(\s|\u3000|\u00a0|$|<)` — 장·절 표제 행
    heading_line: Regex,
    /// 같은 정규식 전체 본문 검색용 가드
    heading_any: Regex,
    /// '제2장 내지 제5장' 인용 구간 — 표제가 아니라 본문이다
    heading_ref_range: Regex,
    /// 장·절 인용으로 시작하는 본문 행 — 표제가 아니다 (#550, #578)
    heading_ref_body: Regex,
}

fn rx() -> &'static Rx {
    static R: OnceLock<Rx> = OnceLock::new();
    R.get_or_init(|| {
        let s = format!("[{}]", py::space_class());
        let d = format!("[{}]", py::decimal_class());
        let mk = |p: String| Regex::new(&p).unwrap();
        Rx {
            // (?m)(?=^\s*제\s*\d+\s*조(?:\s*의\s*\d+)?\s*(?:\(|（|\s|$))
            art_split: mk(format!(r"(?m)\A{s}*제{s}*{d}+{s}*조(?:{s}*의{s}*{d}+)?{s}*(?:\(|（|{s}|$)")),
            art_citation_line: mk(format!(
                // #629: `각 호·항·목`·`본문·단서·전단·후단·전문·후문·규정` 명사구가 이어지면 인용 행이다.
                // #623: 조사(`의·에·을·…`)만 이어지는 행은 인용이 아니다 — `제2조 이 영은 …` 같은
                //       제목 없는 조의 본문이 인용으로 오인되어 조 경계가 사라졌다.
                r"\A{s}*제{s}*{d}+{s}*조(?:{s}*의{s}*{d}+)?{s}+(?:제{s}*{d}+{s}*(?:항|호)|각{s}*(?:호|항|목)|(?:본문|단서|전단|후단|전문|후문|규정)(?:에서|에는|에도|에만|의|에|을|를|은|는|이|가|과|와|및|또는)?(?:{s}|$)|(?:및|또는|과|와|내지|부터|까지)(?:{s}|$))"
            )),
            // (?m)(?=^\s*\d+(?:\s*의\s*\d+)?\.\s)
            item_split: mk(format!(r"\A{s}*{d}+(?:{s}*의{s}*{d}+)?\.{s}")),
            // 행정규칙 평문은 목이 <목> 요소 없이 호 본문 줄로만 실린다.
            // 줄머리 가나다 28자 + 마침표만 목 경계로 본다 (세목 1) 등은 목 본문에 남긴다).
            mok_split: mk(format!(
                r"\A{s}*[가나다라마바사아자차카타파하거너더러머버서어저처커터퍼허]{s}*\."
            )),
            date_line: mk(format!(r"\A{s}*{d}{{4}}\.{s}*{d}{{1,2}}\.")),
            // \s*(\d+)(?:\s*의\s*(\d+))?\.
            para_item_head: mk(format!(r"\A{s}*({d}+)(?:{s}*의{s}*({d}+))?\.")),
            // 제\s*(\d+)\s*조(?:\s*의\s*(\d+))?\s*(?:([\(（])[^\)）]*[\)）])?
            art_text_head: mk(format!(r"\A제{s}*({d}+){s}*조(?:{s}*의{s}*({d}+))?{s}*(?:([\(（])[^\)）]*[\)）])?")),
            // \s*(\d+)(?:\s*의\s*(\d+))?
            item_no: mk(format!(r"\A{s}*({d}+)(?:{s}*의{s}*({d}+))?")),
            // ^\s*\d+(?:의\d+)?\.\s*
            item_lead_no: mk(format!(r"\A{s}*{d}+(?:의{d}+)?\.{s}*")),
            // ^\s*[가..허]\.\s*  — #621: 가~하(14)·거~허(14) 28자 전 구간
            mok_lead_no: mk(format!(r"\A{s}*[가나다라마바사아자차카타파하거너더러머버서어저처커터퍼허]{s}*\.{s}*")),
            // ^\s*(제\d+조(의\d+)?\s*)?삭제\s*(<|〈|\[|$|(\([^)]*\)|（[^）]*）)(\s*(\([^)]*\)|（[^）]*）|<[^>]*>|\[[^\]]*\]|〈[^〉]*〉))*\s*$)
            // #47: '삭제 (날짜)'·'삭제(개정 …)(종전 …)'처럼 소괄호만 이어지면 삭제다.
            // 소괄호 뒤 꺾쇠·대괄호·〈…〉 그룹이 이어지는 혼합 순서도 klaw-check와 같이 삭제다.
            // 뒤에 본문이 이어지면('삭제(…)된 자료') 살아 있는 단위라 끝까지 괄호 그룹만 허용한다.
            // 파이썬 $ 는 끝, 또는 끝의 줄바꿈 바로 앞
            deleted: mk(format!(
                r"\A{s}*(?:제{d}+조(?:의{d}+)?{s}*)?삭제{s}*(?:<|〈|\[|\n?\z|(?:\([^)]*\)|（[^）]*）)(?:{s}*(?:\([^)]*\)|（[^）]*）|<[^>]*>|\[[^\]]*\]|〈[^〉]*〉))*{s}*\n?\z)"
            )),
            // ^[①-㊿]\s*
            lead_circled: mk(format!(r"\A[\x{{2460}}-\x{{32BF}}]{s}*")),
            // #318, #629: 편·장·절·관 및 가지번호('제2장의2'), 연속 계층('제2장제1절') 표제 인식
            heading_line: mk(format!(
                r"\A{s}*제{s}*{d}+{s}*(?:편|장|절|관)(?:{s}*의{s}*{d}+)?(?:{s}*제{s}*{d}+{s}*(?:편|장|절|관)(?:{s}*의{s}*{d}+)?)*(?:{s}|$|<)"
            )),
            heading_any: mk(format!(
                r"(?m)^{s}*제{s}*{d}+{s}*(?:편|장|절|관)(?:{s}*의{s}*{d}+)?(?:{s}*제{s}*{d}+{s}*(?:편|장|절|관)(?:{s}*의{s}*{d}+)?)*(?:{s}|$|<)"
            )),
            // 제\s*\d+\s*(편|장|절|관)(의\d+)?\s*(내지|부터)\s*제\s*\d+\s*(편|장|절|관)(의\d+)?
            heading_ref_range: mk(format!(
                r"제{s}*{d}+{s}*(?:편|장|절|관)(?:{s}*의{s}*{d}+)?{s}*(?:내지|부터){s}*제{s}*{d}+{s}*(?:편|장|절|관)(?:{s}*의{s}*{d}+)?"
            )),
            // #550, #578, #629: 첫 단위(제N편/장/절/관 + 가지번호) 뒤에 병렬·연속 단위나 조사,
            // 또는 '외의/중/각 조·호/본문/단서/규정(조사·적용 등)' 명사구가 이어지면 표제가 아닌 본문 행이다.
            heading_ref_body: mk(format!(
                r"\A{s}*제{s}*{d}+{s}*(?:편|장|절|관)(?:{s}*의{s}*{d}+)?(?:{s}*(?:(?:및|과|와|또는|혹은){s}*)?제{s}*{d}+{s}*(?:편|장|절|관)(?:{s}*의{s}*{d}+)?)*(?:{s}*(?:의|에서|에도|에는|에만|을|를|과|와|부터|까지|에)(?:{s}|$)|{s}+(?:외(?:의|에|에는|에도|에서)|중(?:에서|에는|에도|에)?|각{s}*(?:편|장|절|관|조|항|호|목)(?:에서|에는|에도|에만|의|에|을|를|은|는|이|가|과|와)?|(?:본문|단서|전단|후단|전문|후문)(?:에서|에는|에도|에만|의|에|을|를|은|는|이|가|과|와)?|규정(?:에서|에는|에도|에만|의|에|을|를|은|는|이|가|과|와|{s}+(?:적용|준용|위반|중)))(?:{s}|$))"
            )),
        }
    })
}

fn deleted(s: &str) -> bool {
    rx().deleted.is_match(s)
}

pub(crate) fn item_deleted(s: &str) -> bool {
    let body = match rx().item_lead_no.find(s) {
        Some(m) => &s[m.end()..],
        None => s,
    };
    deleted(body)
}

pub(crate) fn sub_deleted(s: &str) -> bool {
    let body = match rx().mok_lead_no.find(s) {
        Some(m) => &s[m.end()..],
        None => s,
    };
    deleted(body)
}

fn strip_lead_circled(s: &str) -> &str {
    match rx().lead_circled.find(s) {
        Some(m) => &s[m.end()..],
        None => s,
    }
}

/// `re.split(lookahead, text)` (파이썬 3.7+): 앞보기가 맞는 자리마다 자른다. 0 에서 맞으면 첫 조각은 "".
/// `line_start` 이면 앞보기가 `^`(MULTILINE) 로 시작하므로 줄 첫머리만 후보로 본다.
fn split_lookahead<'a>(text: &'a str, at: impl Fn(&'a str, usize) -> bool, line_start: bool) -> Vec<&'a str> {
    let mut cuts = Vec::new();
    if line_start {
        if at(text, 0) {
            cuts.push(0);
        }
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' && at(text, i + 1) {
                cuts.push(i + 1);
            }
        }
    } else {
        for (i, _) in text.char_indices() {
            if at(text, i) {
                cuts.push(i);
            }
        }
    }
    let mut out = Vec::with_capacity(cuts.len() + 1);
    let mut prev = 0;
    for c in cuts {
        out.push(&text[prev..c]);
        prev = c;
    }
    out.push(&text[prev..]);
    out
}

fn art_split(text: &str) -> Vec<&str> {
    let r = rx();
    split_lookahead(
        text,
        |t, i| i < t.len() && r.art_split.is_match(&t[i..]) && !r.art_citation_line.is_match(&t[i..]),
        true,
    )
}

fn item_split(text: &str) -> Vec<&str> {
    let r = rx();
    split_lookahead(
        text,
        |t, i| i < t.len() && r.item_split.is_match(&t[i..]) && !r.date_line.is_match(&t[i..]),
        true,
    )
}

fn sub_split(text: &str) -> Vec<&str> {
    let r = rx();
    split_lookahead(text, |t, i| i < t.len() && r.mok_split.is_match(&t[i..]), true)
}

/// 중첩 반각·전각 괄호를 포함한 조 제목과 머리말 끝 위치를 찾는다 (#581, #623, #632).
fn article_title(body: &str, open_pos: usize) -> (String, usize) {
    let Some(open_ch) = body[open_pos..].chars().next() else {
        return (String::new(), open_pos);
    };
    let close_ch = match open_ch {
        '(' => ')',
        '（' => '）',
        _ => return (String::new(), open_pos),
    };
    let title_start = open_pos + open_ch.len_utf8();
    let line_end = body[open_pos..].find('\n').map_or(body.len(), |i| open_pos + i);
    let mut depth = 0usize;
    for (i, c) in body[open_pos..line_end].char_indices() {
        if c == open_ch {
            depth += 1;
        } else if c == close_ch {
            depth -= 1;
            if depth == 0 {
                let close = open_pos + i;
                return (body[title_start..close].to_string(), close + c.len_utf8());
            }
        }
    }
    if let Some(rel_close) = body[title_start..line_end].find(close_ch) {
        let close = title_start + rel_close;
        (body[title_start..close].to_string(), close + close_ch.len_utf8())
    } else {
        (String::new(), open_pos)
    }
}

fn para_split(text: &str) -> Vec<&str> {
    split_lookahead(text, |t, i| t[i..].chars().next().map_or(false, is_para_mark), false)
}

// ------------------------------------------------------------ AST

fn is_false(b: &bool) -> bool {
    !*b
}

fn alias_text_empty(opt: &Option<String>) -> bool {
    opt.as_deref().map_or(true, str::is_empty)
}

#[derive(Serialize)]
pub struct Sub {
    pub no: Int,
    pub text: String,
    #[serde(skip_serializing_if = "is_false")]
    pub deleted: bool,
}
#[derive(Serialize)]
pub struct Item {
    pub no: Int,
    pub text: String,
    pub subs: Vec<Sub>,
    #[serde(skip_serializing_if = "is_false")]
    pub deleted: bool,
}
#[derive(Serialize)]
pub struct Para {
    pub no: Int,
    pub text: String,
    pub items: Vec<Item>,
    pub deleted: bool,
}
#[derive(Serialize)]
pub struct FineText {
    pub all: String,
    pub paras: Vec<(Int, String)>,
}
/// 키 순서: code, title, text, deleted, paras, [effective], [note_date], [note_detc], [fine_text] — 파이썬 dict 삽입 순서와 같다.
#[derive(Serialize)]
pub struct Art {
    pub code: Int,
    pub title: String,
    pub text: String,
    pub deleted: bool,
    pub paras: Vec<Para>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note_date: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub note_detc: Vec<(String, Vec<String>, String)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fine_text: Option<FineText>,
    #[serde(skip_serializing_if = "is_false")]
    pub no_sem: bool,
    /// 항(paras)까지 의미 분석에서 제외한다 (klaw-verify#103, INV-05).
    /// `no_sem`은 조 본문(제목 자리)만 제외하므로 별표·서식·부록은 항을 분석하고,
    /// 판결 이유·전문만 이 표시로 항 전체를 제외해 반대의견이 규범으로 새지 않게 한다.
    /// 소비자는 키가 없는 구 JSONL에서 no_sem+19..20*SEC 구간을 같은 뜻으로 읽는다.
    #[serde(skip_serializing_if = "is_false")]
    pub no_sem_paras: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub own_name: Option<String>,
}
#[derive(Serialize)]
pub struct Annex {
    pub kind: i64,
    pub code: Int,
    pub title: String,
    pub text: String,
}
#[derive(Serialize)]
pub struct EffValid {
    pub from: String,
    pub n: i64,
    pub unit: &'static str,
    pub text: String,
}

#[derive(Serialize)]
pub struct EffClause {
    pub prom: [i64; 3],
    pub eff: [i64; 3],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub form: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<[i64; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proviso: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid: Option<EffValid>,
}

fn ser_add_signals<S: serde::Serializer>(
    opt: &Option<Vec<(Option<String>, signals::Signal)>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::{SerializeMap, SerializeSeq};

    struct SigInfoRef<'a>(&'a signals::SigInfo);
    impl<'a> Serialize for SigInfoRef<'a> {
        fn serialize<S2: serde::Serializer>(&self, s2: S2) -> Result<S2::Ok, S2::Error> {
            match self.0 {
                signals::SigInfo::Cite(c) => {
                    let mut m = s2.serialize_map(Some(1))?;
                    m.serialize_entry("cite", c)?;
                    m.end()
                }
                signals::SigInfo::Date(y, mo, dd, t) => {
                    let mut m = s2.serialize_map(Some(2))?;
                    m.serialize_entry("date", &[*y, *mo, *dd])?;
                    m.serialize_entry("text", t)?;
                    m.end()
                }
                signals::SigInfo::Word(w) => {
                    let mut m = s2.serialize_map(Some(1))?;
                    m.serialize_entry("word", w)?;
                    m.end()
                }
            }
        }
    }

    let Some(items) = opt else {
        return serializer.serialize_none();
    };
    let mut seq = serializer.serialize_seq(Some(items.len()))?;
    for (d, g) in items {
        seq.serialize_element(&(d, g.kind, SigInfoRef(&g.info), &g.quote))?;
    }
    seq.end()
}

#[derive(Serialize)]
pub struct Law {
    pub file: String,
    pub sha256: String,
    pub id: String,
    pub name: String,
    pub kind: String,
    pub effective: String,
    /// 기본정보의 공포일자·발령일자 (YYYYMMDD). 없거나 달력에 없는 날짜면 "" (#843).
    /// `eff_clause` 가 서지 않는 판본(시행일 모름·부칙 불일치·문맥 전용)에도 판본 공포일을 소비자에게 넘긴다.
    pub prom_date: String,
    pub org: String,
    pub articles: Vec<Art>,
    /// 비지 않은 `<개정문내용>` 글(strip)을 문서 순서대로 이은 것. 없으면 "" (kamend_impact, #196/#843)
    pub amendment: String,
    pub roundtrip_checked: i64,
    pub roundtrip_ok: i64,
    pub structure: &'static str,
    pub eff_clause: Option<EffClause>,
    pub addendum: String,
    pub addendum_date: String,
    /// 마지막 제정·전부개정 뒤 가장 이른 부칙 공포일 (#208)
    pub base_date: String,
    /// 모든 부칙의 문언 신호 (부칙공포일자, 신호). 날짜가 없거나 달력에 없으면 날짜 자리는 None(JSON null)이다.
    /// 같은 부칙이 중복으로 실린 경우는 한 번만 싣는다 (#142/#843). 문맥 전용이면 키가 없다.
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "ser_add_signals")]
    pub add_signals: Option<Vec<(Option<String>, signals::Signal)>>,
    pub annex_known: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub annex_unsure: bool,
    pub annexes: Vec<Annex>,
    /// 부칙이 조항별로 정한 효력 기한 (#214)
    pub expiry: expiry::Expiry,
    /// skeleton() 이 맨 끝에 덧붙인다
    #[serde(skip_serializing_if = "is_false")]
    pub context: bool,
    /// 비법령 문서 전용 메타데이터 (kdocs, #258/#419). 법령일 때는 모두 None.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reg_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_version: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub own_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub case_atom: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fams: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fam: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ratified: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_stats: Option<BTreeMap<String, i64>>,
    #[serde(skip_serializing_if = "alias_text_empty")]
    pub alias_text: Option<String>,
    /// 비법령 문서처럼 검사 대상이 아닌 칸을 일부러 건너뛰었다는 표시 (#843). 보통은 비어 있다.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_checks: Vec<&'static str>,
}

type R<T> = Result<T, String>;

fn artnum(no: &str, branch: &str) -> R<Int> {
    let n = if isdigit(no) { py_int(no)? } else { Int::Small(0) };
    let b = if isdigit(branch) { py_int(branch)? } else { Int::Small(0) };
    Ok(mul1000_add(&n, &b))
}

/// 별표번호·가지번호가 인용 코드로 확정 가능한가 (#15).
/// 숫자 아닌 번호를 코드 0으로 접거나 가지번호 1000 이상을 다음 본번과 겹치게 두면
/// 실제 별표가 목록에 없는 것으로 단정되므로, 확정 불가 단위는 `annex_unsure` 로 전달한다.
pub(crate) fn annex_number_valid(no: &str, branch: &str) -> bool {
    if !isdigit(no) {
        return false;
    }
    if branch.is_empty() {
        return true;
    }
    if !isdigit(branch) {
        return false;
    }
    let mut v: i64 = 0;
    for c in branch.chars() {
        let Some(d) = decimal_value(c) else { return false };
        v = v.saturating_mul(10).saturating_add(d as i64);
        if v >= 1000 {
            return false;
        }
    }
    // 번호 0에 양수 가지번호가 붙으면 인용 코드가 아니다. 가지 0인 0000/00은
    // 법제처 표준 단일 무번호 [별표] 인코딩이라 확정 가능하다 (적대 리뷰 BLK-1).
    !(annex_number_is_zero(no) && v > 0)
}

/// 별표번호 칸이 숫자 0만으로 이루어졌는가 (표준 무번호 별표 후보).
pub(crate) fn annex_number_is_zero(no: &str) -> bool {
    isdigit(no) && no.chars().all(|c| decimal_value(c) == Some(0))
}

/// 평문 호 청크 하나를 호 머리 + 목(subs)으로 나눈다.
/// 구조화 XML 경로(items_of)와 같은 형태라 ast_text 연결·소비자 인덱스가 그대로 맞는다.
/// 목 줄이 없으면 종전과 동일하게 청크 전체가 호 본문이다.
fn item_from_text(no: Int, chunk: &str) -> Item {
    let parts = sub_split(chunk);
    let head = strip(parts[0]).to_string();
    let deleted = item_deleted(&head);
    let subs = parts[1..]
        .iter()
        .map(|p| {
            let text = strip(p).to_string();
            Sub {
                no: Int::Small(parse_mok_no(&text)),
                deleted: sub_deleted(&text),
                text,
            }
        })
        .collect();
    Item { no, text: head, subs, deleted }
}

fn para_from_text(no: Int, text: &str) -> R<Para> {
    let parts = item_split(text);
    let head = parts[0];
    let mut items = Vec::new();
    for p in &parts[1..] {
        let no = match rx().para_item_head.captures(p) {
            Some(m) => artnum(m.get(1).unwrap().as_str(), m.get(2).map_or("", |g| g.as_str()))?,
            None => Int::Small(0),
        };
        items.push(item_from_text(no, p));
    }
    Ok(Para { no, text: strip(head).to_string(), items, deleted: deleted(strip_lead_circled(head)) })
}

fn articles_from_text(full: &str) -> R<Vec<Art>> {
    // #318: 장·절 표제 행('제2장 조직' 등)을 줄 단위 제거 — 제거하지 않으면 앞 조문 본문에 섞여 들어온다.
    // 중간 인용('제2장의', '제2편제1장')은 장·절 뒤에 공백이 없어 heading_line 이 거부한다.
    // #550, #578: 장·절 인용으로 시작하는 본문 행과 서술어로 끝나는 문장은 표제가 아니다.
    let owned;
    let full: &str = if rx().heading_any.is_match(full) {
        let ends_with_da = |ln: &str| -> bool {
            // #578: 개정 연혁 꼬리표를 뗀 뒤 '다.'로 끝나는 서술형 문장인지 본다.
            // 반각 괄호뿐 아니라 전각 괄호(＜ ＞, （ ）, ［ ］, 【 】, 《 》, ｛ ｝, 「 」, 〔 〕)도 벗긴다.
            const CLOSERS: &[(char, char)] = &[
                ('>', '<'),
                (']', '['),
                ('〉', '〈'),
                (')', '('),
                ('＞', '＜'),
                ('）', '（'),
                ('］', '［'),
                ('】', '【'),
                ('》', '《'),
                ('｝', '｛'),
                ('」', '「'),
                ('〕', '〔'),
            ];
            let mut s = strip(ln);
            while !s.is_empty() {
                if s.ends_with("&gt;") {
                    if let Some(i) = s.rfind("&lt;") {
                        s = strip(&s[..i]);
                        continue;
                    }
                }
                let mut cut = None;
                for (close, open) in CLOSERS {
                    if s.ends_with(*close) {
                        cut = s.rfind(*open);
                        break;
                    }
                }
                match cut {
                    Some(i) => s = strip(&s[..i]),
                    None => break,
                }
            }
            const PRED_TAILS: &[&str] = &[
                "한다", "된다", "있다", "없다", "본다", "는다", "른다", "진다", "준다", "둔다",
                "친다", "난다", "낸다", "온다", "간다", "든다", "같다", "다르다", "아니다",
                "것이다", "바이다", "수이다", "뿐이다", "따름이다",
            ];
            s.ends_with("다.") || PRED_TAILS.iter().any(|t| s.ends_with(t))
        };
        owned = full
            .split('\n')
            .filter(|ln| {
                !(rx().heading_line.is_match(ln)
                    && !rx().heading_ref_range.is_match(ln)
                    && !rx().heading_ref_body.is_match(ln)
                    && !ends_with_da(ln))
            })
            .collect::<Vec<&str>>()
            .join("\n");
        &owned
    } else {
        full
    };
    let mut arts = Vec::new();
    for chunk in art_split(full) {
        let body = strip(chunk);
        let m = match rx().art_text_head.captures(body) {
            Some(m) => m,
            None => continue,
        };
        let code = artnum(m.get(1).unwrap().as_str(), m.get(2).map_or("", |g| g.as_str()))?;
        let (title, mend) = match m.get(3) {
            Some(g) => article_title(body, g.start()),
            None => (String::new(), m.get(0).unwrap().end()),
        };
        let mut paras = Vec::new();
        let rest = &body[mend..];
        let ps = para_split(rest);
        let head: String;
        if ps.len() > 1 {
            for (k, p) in ps[1..].iter().enumerate() {
                let ps_ = strip(p);
                paras.push(para_from_text(Int::Small(circled(prefix_chars(ps_, 1), k as i64 + 1)), ps_)?);
            }
            head = format!("{}{}", &body[..mend], ps[0]);
        } else {
            let mut pp = para_from_text(Int::Small(0), rest)?;
            let sep = if !pp.items.is_empty() { prefix_chars(&pp.items[0].text, 10).to_string() } else { String::new() };
            head = if sep.is_empty() {
                body.to_string()
            } else {
                // body[m.end():].split(sep)[0]
                let first = match rest.find(sep.as_str()) {
                    Some(i) => &rest[..i],
                    None => rest,
                };
                format!("{}{}", &body[..mend], first)
            };
            if !pp.items.is_empty() {
                pp.text = String::new();
                paras.push(pp);
            }
        }
        arts.push(Art {
            code,
            title,
            text: strip(&head).to_string(),
            deleted: deleted(body),
            paras,
            effective: None,
            note_date: None,
            note_detc: vec![],
            fine_text: None,
            no_sem: false,
            no_sem_paras: false,
            own_name: None,
        });
    }
    Ok(arts)
}

struct NoteRx {
    mark: Regex,
    detc: Regex,
    case_no: Regex,
    ymd: Regex,
    amend_act: Regex,
}

fn note_rx() -> &'static NoteRx {
    static R: OnceLock<NoteRx> = OnceLock::new();
    R.get_or_init(|| NoteRx {
        mark: Regex::new(r"[\[〔【]([^\]〕】]*(?:개\s*정|신\s*설|이\s*동)[^\]〕】]*)[\]〕】]").unwrap(),
        detc: Regex::new(r"\[\s*(단순위헌|헌법불합치|한정위헌|한정합헌)\s*[,，]\s*((?:\d{2,4}헌[가-힣]{1,2}\d+\s*[,，·ㆍ]?\s*)+)[,，]?\s*(\d{4}\.\s*\d{1,2}\.\s*\d{1,2})").unwrap(),
        case_no: Regex::new(r"\d{2,4}헌[가-힣]{1,2}\d+").unwrap(),
        ymd: Regex::new(r"(\d{4})\.\s*(\d{1,2})\.\s*(\d{1,2})").unwrap(),
        amend_act: Regex::new(r"개정함|삭제함").unwrap(),
    })
}

fn note_ymd(s: &str) -> String {
    let cs: Vec<(usize, char)> = s.char_indices().collect();
    let mut i = 0;
    while i < cs.len() {
        if is_decimal(cs[i].1) {
            let mut j = i;
            while j < cs.len() && is_decimal(cs[j].1) {
                j += 1;
            }
            if j - i == 8 {
                let end = if j < cs.len() { cs[j].0 } else { s.len() };
                return s[cs[i].0..end].to_string();
            }
            i = j;
        } else {
            i += 1;
        }
    }
    if let Some(d) = note_rx().ymd.captures(s) {
        let m: u32 = d[2].parse().unwrap_or(0);
        let dd: u32 = d[3].parse().unwrap_or(0);
        return format!("{}{:02}{:02}", &d[1], m, dd);
    }
    String::new()
}

/// `<조문참고자료>` 의 헌재 결정 주석 (#208).
pub fn note_detc(note: &str) -> Vec<(String, Vec<String>, String)> {
    let rx = note_rx();
    let mut out = Vec::new();
    for m in rx.detc.captures_iter(note) {
        let ruling = match &m[1] {
            "단순위헌" => "위헌",
            other => other,
        };
        let cases: Vec<String> = rx.case_no.find_iter(&m[2]).map(|c| c.as_str().to_string()).collect();
        out.push((ruling.to_string(), cases, note_ymd(&m[3])));
    }
    out
}

/// `<조문참고자료>` 의 개정·신설·이동 표지 중 가장 늦은 날짜 'YYYYMMDD' (#209).
pub fn note_date(note: &str) -> String {
    let rx = note_rx();
    let mut best = String::new();
    for m in rx.mark.captures_iter(note) {
        let g1 = &m[1];
        if g1.contains("유효") {
            continue;
        }
        if rx.case_no.is_match(g1) && !rx.amend_act.is_match(g1) {
            continue;
        }
        for d in rx.ymd.captures_iter(g1) {
            let mm: u32 = d[2].parse().unwrap_or(0);
            let dd: u32 = d[3].parse().unwrap_or(0);
            let s = format!("{}{:02}{:02}", &d[1], mm, dd);
            if s > best {
                best = s;
            }
        }
    }
    best
}

fn part_bucket(name: &str, n: i64) -> Result<i64, String> {
    if n <= 0 {
        return Err(format!("invalid --part divisor: {n} (expected N > 0)"));
    }
    let mut fam = norm(name);
    for suf in ["시행규칙", "시행령"] {
        if let Some(f) = fam.strip_suffix(suf) {
            fam = f.to_string();
            break;
        }
    }
    let h = md5::compute_hex8(fam.as_bytes());
    Ok((h as i64) % n)
}

fn skeleton(law: &mut Law) {
    law.context = true;
    law.addendum = String::new();
    law.roundtrip_checked = 0;
    law.roundtrip_ok = 0;
    for x in law.annexes.iter_mut() {
        x.text = String::new();
    }
    for a in law.articles.iter_mut() {
        let paras: Vec<(Int, String)> = a
            .paras
            .iter()
            .map(|p| {
                let mut v: Vec<&str> = vec![&p.text];
                v.extend(p.items.iter().map(|it| it.text.as_str()));
                v.extend(p.items.iter().flat_map(|it| it.subs.iter().map(|s| s.text.as_str())));
                (p.no.clone(), v.join(" "))
            })
            .collect();
        let mut w: Vec<&str> = vec![&a.text];
        w.extend(paras.iter().map(|(_, t)| t.as_str()));
        let whole = w.join(" ");
        if whole.contains("과태료") {
            a.fine_text = Some(FineText { all: whole, paras });
        }
        a.text = String::new();
        for p in a.paras.iter_mut() {
            p.text = String::new();
            for it in p.items.iter_mut() {
                it.text = String::new();
                for s in it.subs.iter_mut() {
                    s.text = String::new();
                }
            }
        }
    }
}

fn ast_text(art: &Art) -> String {
    let mut s = art.text.clone();
    for p in &art.paras {
        s.push_str(&p.text);
        for it in &p.items {
            s.push_str(&it.text);
            for sb in &it.subs {
                s.push_str(&sb.text);
            }
        }
    }
    s
}

// ------------------------------------------------------------ ElementTree(lxml) 의미

/// lxml 의 태그 비교: 이름공간이 있으면 태그는 "{ns}이름" 이라 우리 태그와 같을 수 없다.
fn is_tag(n: &El, tag: &str) -> bool {
    n.is_tag(tag)
}

fn tag_in(n: &El, tags: &[&str]) -> bool {
    n.tag_in(tags)
}

/// `el.find(tag)`: 첫 직계 자식
fn find<'a, 'i>(el: El<'a, 'i>, tag: &str) -> Option<El<'a, 'i>> {
    el.children().find(|c| is_tag(c, tag))
}

/// `el.findall(tag)`
fn findall<'a, 'i>(el: El<'a, 'i>, tag: &'a str) -> impl Iterator<Item = El<'a, 'i>> + 'a {
    el.children().filter(move |c| is_tag(c, tag))
}

/// `el.find(".//" + tag)`: 문서 순서로 첫 자손 (자기 자신은 빼고)
fn find_desc<'a, 'i>(el: El<'a, 'i>, tag: &str) -> Option<El<'a, 'i>> {
    el.descendants().skip(1).find(|c| is_tag(c, tag))
}

/// `el.iter(tag)`: 자기 자신을 포함한 문서 순서
fn iter_tag<'a, 'i>(el: El<'a, 'i>, tag: &'a str) -> impl Iterator<Item = El<'a, 'i>> + 'a {
    el.descendants().filter(move |c| is_tag(c, tag))
}

/// `el.text` (dom.rs 참고)
fn text<'a>(el: El<'a, '_>) -> Option<&'a str> {
    el.text()
}

fn txt(el: El, tag: &str) -> String {
    match find(el, tag).and_then(text) {
        Some(t) => strip(t).to_string(),
        None => String::new(),
    }
}

fn first(el: Option<El>, tags: &[&str], deep: bool) -> String {
    let el = match el {
        Some(e) => e,
        None => return String::new(),
    };
    for t in tags {
        if let Some(x) = find(el, t) {
            if let Some(s) = text(x) {
                let s = strip(s);
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
    }
    if deep {
        for t in tags {
            if let Some(x) = find_desc(el, t) {
                if let Some(s) = text(x) {
                    let s = strip(s);
                    if !s.is_empty() {
                        return s.to_string();
                    }
                }
            }
        }
    }
    String::new()
}

fn roundtrip(unit: El, art: &Art) -> bool {
    let mut want = String::new();
    for x in unit.descendants() {
        if tag_in(&x, BODY_TAGS) {
            if let Some(t) = text(x) {
                want.push_str(t);
            }
        }
    }
    norm(&want) == norm(&ast_text(art))
}

fn item_no(ho: El) -> R<Int> {
    let s = txt(ho, "호번호");
    let m = match rx().item_no.captures(&s) {
        Some(m) => m,
        None => return Ok(Int::Small(0)),
    };
    let br = match m.get(2) {
        Some(g) if !g.as_str().is_empty() => g.as_str().to_string(),
        _ => txt(ho, "호가지번호"),
    };
    artnum(m.get(1).unwrap().as_str(), if br != "0" { &br } else { "" })
}

fn items_of(parent: El) -> R<Vec<Item>> {
    let mut items = Vec::new();
    for ho in findall(parent, "호") {
        let htext = txt(ho, "호내용");
        let hdel = item_deleted(&htext);
        let mut item = Item { no: item_no(ho)?, text: htext, subs: vec![], deleted: hdel };
        for mok in findall(ho, "목") {
            let mm = txt(mok, "목번호");
            let mtext = txt(mok, "목내용");
            let mdel = sub_deleted(&mtext);
            // 목번호는 숫자·괄호·원문자·빈 값까지 `parse_mok_no` 가 읽고(#632), 가~허 28자도 같은 표를 쓴다.
            item.subs.push(Sub { no: Int::Small(parse_mok_no(&mm)), text: mtext, deleted: mdel });
        }
        if item.subs.is_empty() {
            // <목> 요소 없이 호내용 평문에 목 줄이 실린 경우도 같은 구조로 올린다.
            let parsed = item_from_text(item.no.clone(), &item.text);
            if !parsed.subs.is_empty() {
                item.text = parsed.text;
                item.subs = parsed.subs;
                item.deleted = parsed.deleted;
            }
        }
        items.push(item);
    }
    Ok(items)
}

/// `os.path.basename`
fn basename(p: &str) -> &str {
    match p.rfind('/') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

/// `os.path.splitext(p)[0]`: 맨 앞의 점들은 확장자 구분으로 보지 않는다.
fn splitext_stem(p: &str) -> &str {
    let sep = p.rfind('/').map(|i| i as isize).unwrap_or(-1);
    if let Some(dot) = p.rfind('.') {
        if dot as isize > sep {
            let start = (sep + 1) as usize;
            if p[start..dot].bytes().any(|b| b != b'.') {
                return &p[..dot];
            }
        }
    }
    p
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

/// XML 선언(`<?xml … ?>`)의 의사 속성(pseudo-attribute). 문법(XML 1.0 2.8)에 맞게 읽고 검사한다(#763).
#[derive(Default, Debug, PartialEq, Eq)]
struct Decl {
    version: String,
    encoding: Option<String>,
    standalone: Option<String>,
}

/// 선언을 문법대로 읽는다. 선언이 없으면 `None`. `encoding==="UTF-8"` 처럼 따옴표가 겹치거나
/// 알 수 없는 속성·순서 위반이 있으면 오류다.
fn parse_decl(text: &str) -> R<Option<Decl>> {
    let Some(rest) = text.strip_prefix("<?xml") else {
        return Ok(None);
    };
    if !rest.starts_with([' ', '\t', '\r', '\n']) {
        return Ok(None); // `<?xml-stylesheet` 같은 처리명령
    }
    let mut s = rest;
    let mut d = Decl::default();
    let mut order: Vec<&str> = Vec::new();
    loop {
        // 의사 속성 사이는 공백으로 갈라야 한다: `version="1.0"encoding="UTF-8"` 은 문법 위반이다.
        let trimmed = s.trim_start_matches([' ', '\t', '\r', '\n']);
        let had_ws = trimmed.len() != s.len();
        s = trimmed;
        if s.starts_with("?>") {
            break;
        }
        if s.is_empty() {
            return Err("XMLSyntaxError: XML declaration not well-formed".into());
        }
        if !had_ws {
            return Err("XMLSyntaxError: XML declaration not well-formed: attributes must be separated by whitespace".into());
        }
        let name_end = s
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(s.len());
        let name = &s[..name_end];
        if name.is_empty() {
            return Err("XMLSyntaxError: XML declaration not well-formed".into());
        }
        s = s[name_end..].trim_start_matches([' ', '\t', '\r', '\n']);
        let Some(r) = s.strip_prefix('=') else {
            return Err(format!("XMLSyntaxError: XML declaration not well-formed: '{name}' needs '='"));
        };
        s = r.trim_start_matches([' ', '\t', '\r', '\n']);
        let Some(quote) = s.chars().next().filter(|c| *c == '"' || *c == '\'') else {
            return Err(format!("XMLSyntaxError: XML declaration not well-formed: value of '{name}' is not quoted"));
        };
        let after = &s[quote.len_utf8()..];
        let Some(end) = after.find(quote) else {
            return Err(format!("XMLSyntaxError: XML declaration not well-formed: value of '{name}' is not closed"));
        };
        let value = &after[..end];
        s = &after[end + quote.len_utf8()..];
        if order.contains(&name) {
            return Err(format!("XMLSyntaxError: XML declaration not well-formed: duplicate attribute '{name}'"));
        }
        // 값 앞뒤 공백을 다듬어 수용하지 않는다: `encoding=" UTF-8"` 은 선언된 이름이 아니다.
        if value.trim_matches([' ', '\t', '\r', '\n']) != value {
            return Err(format!("XMLSyntaxError: XML declaration not well-formed: value of '{name}' has surrounding whitespace"));
        }
        match name {
            "version" => {
                if !order.is_empty() {
                    return Err("XMLSyntaxError: XML declaration not well-formed: 'version' must come first".into());
                }
                let num = value.strip_prefix("1.").unwrap_or("");
                if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit()) {
                    return Err(format!("XMLSyntaxError: XML declaration not well-formed: unsupported version {value}"));
                }
                d.version = value.to_string();
            }
            "encoding" => {
                if order.contains(&"standalone") {
                    return Err("XMLSyntaxError: XML declaration not well-formed: 'encoding' must come before 'standalone'".into());
                }
                d.encoding = Some(value.to_string());
            }
            "standalone" => {
                if value != "yes" && value != "no" {
                    return Err(format!("XMLSyntaxError: XML declaration not well-formed: standalone is {value}"));
                }
                d.standalone = Some(value.to_string());
            }
            other => {
                return Err(format!("XMLSyntaxError: XML declaration not well-formed: unknown attribute '{other}'"));
            }
        }
        order.push(name);
    }
    if d.version.is_empty() {
        return Err("XMLSyntaxError: XML declaration not well-formed: 'version' is missing".into());
    }
    Ok(Some(d))
}

/// XML 인코딩 이름(XML 1.0 4.3.3 EncName)만 정식 이름으로 바꾼다. WHATWG HTML 라벨 표는 쓰지 않는다.
/// `utf8`·`latin1` 같은 HTML 라벨은 여기서 걸린다(#763).
fn xml_encoding_name(label: &str) -> R<&'static str> {
    let up = label.to_ascii_uppercase();
    Ok(match up.as_str() {
        "UTF-8" => "UTF-8",
        "UTF-16LE" => "UTF-16LE",
        "UTF-16BE" => "UTF-16BE",
        "ISO-8859-1" | "ISO8859-1" | "ISO_8859-1" => "ISO-8859-1",
        "US-ASCII" | "ASCII" => "US-ASCII",
        "EUC-KR" | "KS_C_5601-1987" | "KSC5601" | "CP949" | "MS949" | "UHC" => "EUC-KR",
        "WINDOWS-1252" | "CP1252" => "WINDOWS-1252",
        // `UTF-16` 은 BOM(또는 UTF-16 바이트 모양)이 정한다(아래에서 맞춘다).
        "UTF-16" => "UTF-16",
        _ => return Err(format!("XMLSyntaxError: unsupported encoding {label}")),
    })
}

/// 정해진 이름으로 바이트를 푼다. 실패는 오류다(손실 디코드로 넘기지 않는다).
fn decode_with(name: &str, raw: &[u8]) -> Result<String, String> {
    if name == "UTF-8" {
        return match std::str::from_utf8(raw) {
            Ok(s) => Ok(s.to_string()),
            Err(_) => Err("XMLSyntaxError: invalid UTF-8".to_string()),
        };
    }
    if name == "US-ASCII" {
        if let Some(b) = raw.iter().find(|&&b| b >= 0x80) {
            return Err(format!("XMLSyntaxError: invalid US-ASCII byte 0x{b:02X}"));
        }
        // 모든 바이트가 7비트임을 확인했다
        return Ok(String::from_utf8(raw.to_vec()).map_err(|_| "XMLSyntaxError: invalid US-ASCII".to_string())?);
    }
    if name == "ISO-8859-1" {
        return Ok(encoding_rs::mem::decode_latin1(raw).into_owned());
    }
    let (t, had_err) = match name {
        "WINDOWS-1252" => encoding_rs::WINDOWS_1252.decode_without_bom_handling(raw),
        "EUC-KR" => encoding_rs::EUC_KR.decode_without_bom_handling(raw),
        "UTF-16LE" => encoding_rs::UTF_16LE.decode_without_bom_handling(raw),
        "UTF-16BE" => encoding_rs::UTF_16BE.decode_without_bom_handling(raw),
        other => return Err(format!("XMLSyntaxError: unsupported encoding {other}")),
    };
    if had_err {
        return Err(format!("XMLSyntaxError: invalid {name}"));
    }
    Ok(t.into_owned())
}

/// 본문 앞의 XML 선언(`<?xml … ?>`)을 ASCII 로 읽는다. UTF-8 로 풀리지 않으면 `None`.
fn decl_head(body: &[u8]) -> Option<&str> {
    if !body.starts_with(b"<?xml") {
        return None;
    }
    let end = body.windows(2).position(|w| w == b"?>")?;
    std::str::from_utf8(&body[..end + 2]).ok()
}

/// 바이트 → 글. BOM 과 XML 선언의 encoding 을 따르고, 둘이 어긋나면 진단한다(#763).
/// BOM 이 없으면 첫 바이트 모양으로 UTF-16 을 알아본다(XML 1.0 부록 F).
fn decode(raw: &[u8]) -> R<std::borrow::Cow<'_, str>> {
    let (bom, bom_len) = match encoding_rs::Encoding::for_bom(raw) {
        Some((e, n)) => (Some(e.name().to_string()), n),
        None => (None, 0),
    };
    let body = &raw[bom_len..];
    let from_bytes = if body.starts_with(b"\x3C\x00") {
        Some("UTF-16LE")
    } else if body.starts_with(b"\x00\x3C") {
        Some("UTF-16BE")
    } else {
        None
    };
    let prov = match (&bom, from_bytes) {
        (Some(b), Some(f)) if b.as_str() != f => {
            return Err(format!("XMLSyntaxError: BOM says {b} but the bytes are {f}"));
        }
        (Some(b), _) => b.clone(),
        (None, Some(f)) => f.to_string(),
        (None, None) => "UTF-8".to_string(),
    };
    let utf16 = prov == "UTF-16LE" || prov == "UTF-16BE";
    // 선언은 ASCII 이므로 본문을 풀기 전에 읽을 수 있다. UTF-16 은 풀고 나서 읽는다.
    let decl = if utf16 {
        None
    } else {
        match decl_head(body) {
            Some(h) => parse_decl(h)?,
            None => None,
        }
    };
    let mut target = prov.clone();
    if let Some(d) = &decl {
        if let Some(label) = &d.encoding {
            let want = xml_encoding_name(label)?;
            let want = if want == "UTF-16" {
                // `UTF-16` 은 BOM 이 정한다. BOM 도 UTF-16 바이트 모양도 없으면 UTF-8 로 읽을 수 없다.
                match prov.as_str() {
                    "UTF-16LE" | "UTF-16BE" => prov.as_str(),
                    _ => return Err("XMLSyntaxError: encoding UTF-16 declared but the document is not UTF-16".into()),
                }
            } else {
                want
            };
            if want != prov {
                if bom.is_some() {
                    return Err(format!("XMLSyntaxError: BOM says {prov} but the XML declaration says {label}"));
                }
                if from_bytes.is_some() {
                    return Err(format!("XMLSyntaxError: the bytes are {prov} but the XML declaration says {label}"));
                }
                target = want.to_string();
            }
        }
    }
    let text = decode_with(&target, body)?;
    if utf16 {
        // 풀고 나서 선언을 읽어 BOM/바이트와 맞는지 본다.
        if let Some(d) = parse_decl(&text)? {
            if let Some(label) = d.encoding {
                let want = xml_encoding_name(&label)?;
                if want != "UTF-16" && want != prov {
                    return Err(format!("XMLSyntaxError: the bytes are {prov} but the XML declaration says {label}"));
                }
            }
        }
    }
    Ok(text.into())
}

/// 바이트 → 글. 문서 파서와 같은 정책(BOM·XML 선언의 encoding, 불일치 진단)으로 푼다(#763).
pub fn decode_xml_bytes(raw: &[u8]) -> R<String> {
    Ok(decode(raw)?.into_owned())
}

/// `parse_law_xml(path, is_ctx, part)`. 오류는 파이썬에서 예외가 나는 경우다.
pub fn parse_law_xml(path: &str, is_ctx: bool, part: Option<(i64, i64)>, strict: bool) -> R<Law> {
    Ok(parse_law_xml_report(path, is_ctx, part, strict).map_err(|e| e.message)?.law)
}

/// 손상 수리(제어문자 제거, 맨 `&` 이스케이프)의 사실. 수리했는데 조용히 넘기지 않도록 레코드에 싣는다(#763).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Serialize)]
pub struct Repairs {
    /// XML 1.0 Char 가 아니어서 지운 글자 수
    pub bad_chars: usize,
    /// 이스케이프되지 않은 `&` 를 `&amp;` 로 바꾼 수
    pub amps: usize,
}

impl Repairs {
    pub fn is_empty(&self) -> bool {
        self.bad_chars == 0 && self.amps == 0
    }
}

/// 법령 한 건과, 그 파싱에서 실제로 일어난 수리.
pub struct Parsed {
    pub law: Law,
    pub repairs: Repairs,
}

/// 파싱 실패와, 실패하기 전에 시도한 손상 수리의 사실.
/// 수리 후에도 다시 읽기에 실패하면 오류 레코드에도 `repairs` 가 실려야 손상 정도를 볼 수 있다(#763).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseFailure {
    pub message: String,
    pub repairs: Repairs,
}

impl From<String> for ParseFailure {
    fn from(message: String) -> Self {
        ParseFailure { message, repairs: Repairs::default() }
    }
}

impl From<&str> for ParseFailure {
    fn from(message: &str) -> Self {
        ParseFailure { message: message.to_string(), repairs: Repairs::default() }
    }
}

impl std::fmt::Display for ParseFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// `parse_law_xml` 과 같고, 손상 수리 사실을 함께 돌려준다. 실패해도 시도한 수리는 오류에 실린다.
pub fn parse_law_xml_report(
    path: &str,
    is_ctx: bool,
    part: Option<(i64, i64)>,
    strict: bool,
) -> Result<Parsed, ParseFailure> {
    let raw = std::fs::read(path).map_err(|e| ParseFailure::from(format!("OSError: {}", e)))?;
    parse_law_bytes_report(path, &raw, is_ctx, part, strict)
}

/// XML 1.0 비허용 제어문자(C0 등)를 제거하고 CDATA 밖의 이스케이프 안 된 `&` 를 `&amp;` 로 보정한다.
/// 정상 XML 파싱이 실패했을 때만 폴백으로 사용한다. 수리 사실은 [`sanitize_xml_lossy_report`] 로 받는다.
pub fn sanitize_xml_lossy(xml: &str) -> String {
    sanitize_xml_lossy_report(xml).0
}

/// [`sanitize_xml_lossy`] 와 같고, 무엇을 몇 개 고쳤는지 함께 돌려준다(#763).
///
/// 주석·CDATA·처리명령·속성값·DOCTYPE 내부 부분집합을 구분해 다룬다: CDATA 는 `<![CDATA[` 가 본문 자리에서
/// 시작할 때만 열리고, 주석·처리명령·CDATA·부분집합 안의 `&` 는 그 자리에서 이미 정당하므로 건드리지 않는다.
/// 부분집합(`[...]`) 안 주석의 `>` 에서 태그가 끝난 것으로 보지 않는다(#763).
pub fn sanitize_xml_lossy_report(xml: &str) -> (String, Repairs) {
    /// 주석·처리명령·DTD 리터럴이 끝나면 돌아갈 자리.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Back {
        Text,
        Doctype,
        Subset,
    }
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum M {
        Text,
        Comment(Back),
        Cdata,
        Pi(Back),
        Tag,
        Attr(char),
        Doctype,
        Subset,
        DtdAttr(char, Back),
    }
    fn back_state(b: Back) -> M {
        match b {
            Back::Text => M::Text,
            Back::Doctype => M::Doctype,
            Back::Subset => M::Subset,
        }
    }
    let mut out = String::with_capacity(xml.len() + 32);
    let mut rep = Repairs::default();
    let bytes = xml.as_bytes();
    let mut i = 0usize;
    let mut m = M::Text;
    while i < xml.len() {
        let rest = &xml[i..];
        match m {
            M::Text => {
                if rest.starts_with("<!--") {
                    out.push_str("<!--");
                    i += 4;
                    m = M::Comment(Back::Text);
                } else if rest.starts_with("<![CDATA[") {
                    out.push_str("<![CDATA[");
                    i += 9;
                    m = M::Cdata;
                } else if rest.starts_with("<?") {
                    out.push_str("<?");
                    i += 2;
                    m = M::Pi(Back::Text);
                } else if rest.starts_with("<!DOCTYPE")
                    && rest[9..].starts_with([' ', '\t', '\r', '\n'])
                {
                    out.push_str("<!DOCTYPE");
                    i += 9;
                    m = M::Doctype;
                } else if rest.starts_with('<') {
                    out.push('<');
                    i += 1;
                    m = M::Tag;
                } else {
                    let c = rest.chars().next().unwrap();
                    if is_bad_xml_char(c) {
                        rep.bad_chars += 1;
                        i += c.len_utf8();
                        continue;
                    }
                    if c == '&' && !is_valid_entity_at(&bytes[i..]) {
                        rep.amps += 1;
                        out.push_str("&amp;");
                        i += 1;
                        continue;
                    }
                    out.push(c);
                    i += c.len_utf8();
                }
            }
            M::Comment(_) | M::Pi(_) | M::Cdata => {
                let (close, next) = match m {
                    M::Comment(b) => ("-->", back_state(b)),
                    M::Pi(b) => ("?>", back_state(b)),
                    _ => ("]]>", M::Text),
                };
                if rest.starts_with(close) {
                    out.push_str(close);
                    i += close.len();
                    m = next;
                } else {
                    let c = rest.chars().next().unwrap();
                    if is_bad_xml_char(c) {
                        rep.bad_chars += 1;
                    } else {
                        out.push(c);
                    }
                    i += c.len_utf8();
                }
            }
            M::Doctype | M::Subset => {
                let back = if m == M::Doctype { Back::Doctype } else { Back::Subset };
                if rest.starts_with("<!--") {
                    out.push_str("<!--");
                    i += 4;
                    m = M::Comment(back);
                } else if rest.starts_with("<?") {
                    out.push_str("<?");
                    i += 2;
                    m = M::Pi(back);
                } else {
                    let c = rest.chars().next().unwrap();
                    if is_bad_xml_char(c) {
                        rep.bad_chars += 1;
                        i += c.len_utf8();
                        continue;
                    }
                    out.push(c);
                    i += c.len_utf8();
                    // 부분집합 안 선언의 `>`·`&` 는 본문이 아니다: `]` 로 부분집합이 닫힐 때까지 그대로 둔다.
                    // 리터럴(엔티티 값·외부 식별자) 안의 `>`·`]`·`&` 도 건드리지 않는다.
                    m = match (m, c) {
                        (M::Doctype, '[') => M::Subset,
                        (M::Doctype, '>') => M::Text,
                        (M::Subset, ']') => M::Doctype,
                        (_, '"' | '\'') => M::DtdAttr(c, back),
                        (cur, _) => cur,
                    };
                }
            }
            M::DtdAttr(q, back) => {
                let c = rest.chars().next().unwrap();
                if c == q {
                    out.push(c);
                    i += 1;
                    m = back_state(back);
                } else if is_bad_xml_char(c) {
                    rep.bad_chars += 1;
                    i += c.len_utf8();
                } else {
                    out.push(c);
                    i += c.len_utf8();
                }
            }
            M::Tag => {
                let c = rest.chars().next().unwrap();
                if c == '"' || c == '\'' {
                    out.push(c);
                    i += 1;
                    m = M::Attr(c);
                } else if c == '>' {
                    out.push(c);
                    i += 1;
                    m = M::Text;
                } else {
                    if is_bad_xml_char(c) {
                        rep.bad_chars += 1;
                    } else {
                        out.push(c);
                    }
                    i += c.len_utf8();
                }
            }
            M::Attr(q) => {
                let c = rest.chars().next().unwrap();
                if c == q {
                    out.push(c);
                    i += 1;
                    m = M::Tag;
                } else if is_bad_xml_char(c) {
                    rep.bad_chars += 1;
                    i += c.len_utf8();
                } else if c == '&' && !is_valid_entity_at(&bytes[i..]) {
                    rep.amps += 1;
                    out.push_str("&amp;");
                    i += 1;
                } else {
                    out.push(c);
                    i += c.len_utf8();
                }
            }
        }
    }
    (out, rep)
}

fn is_bad_xml_char(c: char) -> bool {
    let u = c as u32;
    (u < 0x20 && u != 0x09 && u != 0x0A && u != 0x0D) || u == 0xFFFE || u == 0xFFFF
}

/// `&` 자리의 엔티티·문자 참조가 유효한가. 문자 참조는 XML 1.0 Char 여야 한다(`&#0;`, `&#xD800;` 은 아니다).
fn is_valid_entity_at(s: &[u8]) -> bool {
    // s[0] == b'&'
    let rest = &s[1..];
    for kw in [b"amp;".as_slice(), b"lt;", b"gt;", b"quot;", b"apos;"] {
        if rest.starts_with(kw) {
            return true;
        }
    }
    let (digits, radix) = if rest.starts_with(b"#x") || rest.starts_with(b"#X") {
        (&rest[2..], 16u32)
    } else if rest.starts_with(b"#") {
        (&rest[1..], 10u32)
    } else {
        return false;
    };
    let mut j = 0usize;
    while j < digits.len() && (digits[j] as char).is_digit(radix) {
        j += 1;
    }
    if j == 0 || j >= digits.len() || digits[j] != b';' {
        return false;
    }
    let text = std::str::from_utf8(&digits[..j]).unwrap_or("");
    match u32::from_str_radix(text, radix).ok().and_then(char::from_u32) {
        Some(c) => dom::is_xml_char(c),
        None => false,
    }
}

/// 자치법규 `<별표제목>` 에서 `(종류, 번호코드)` 목록을 뽑는다 (#252, #486).
/// 예: `"별표1의회배지"` → `[(1, 1000)]`, `"별표1,2(기준연한 등)"` → `[(1, 1000), (1, 2000)]`,
/// `"별지 제1호의2서식"` → `[(2, 1002)]`, `"별지1,2,5호서식"` → `[(2, 1000), (2, 2000), (2, 5000)]`,
/// `"별표1~별표5"` → `1..=5`, `"별지1호부터 별지23호서식"` → `1..=23`.
pub fn parse_annex_title(title: &str) -> Vec<(i64, Int)> {
    // 후미 "(... 관련)" 부기 안의 서식 교차참조는 이 별표의 번호가 아니다.
    // 후행 개정연혁 태그(<개정 ...>, [전문개정 ...])를 걷어낸 뒤 균형 잡힌
    // 괄호 구간이 "관련"을 포함하면 제목 본체만 남긴다 (적대 재리뷰 NB).
    // 선두 "[별표 1 - 제3조 관련]" 헤더 자체는 지우지 않는다.
    let title = {
        // 관련/개정 부기 괄호 구간은 말미가 아니어도(제목 접미가 붙어도)
        // 구간 단위로 제거한다. 선두 헤더 구간("[별표 1 - 제3조 관련]")과
        // 헤더+부기를 감싼 외곽 구간("[별표 1(별지 제2호서식 관련)]")은
        // 지우지 않고 안쪽 부기 구간만 제거한다. 이중 외곽도 같은 규칙으로
        // 재귀적으로 처리된다 (적대 재검증 합당 NB-1).
        fn close_of(open: char) -> Option<char> {
            match open {
                '(' => Some(')'),
                '[' => Some(']'),
                '<' => Some('>'),
                '（' => Some('）'),
                '【' => Some('】'),
                '〔' => Some('〕'),
                _ => None,
            }
        }
        fn related_or_revision(seg: &str) -> bool {
            seg.contains("관련") || ["개정", "신설", "삭제"].iter().any(|k| seg.contains(k))
        }
        // 구간 자체가 별표/별지 헤더라 지우면 안 되는가. 선두·비선두를
        // 가리지 않고 내용이 헤더(별표/별지/서식 + 번호, 그리고 중첩된
        // 관련 부기나 조문 참조 대시)일 때만 보존한다. "(별지 제2호서식
        // 관련)"·"(별표 1 - 별지 제2호서식 관련)"처럼 참조만 담은 관련
        // 구간은 선두에 있어도 교차참조 부기로 제거한다 (적대 재리뷰 NB-2).
        fn is_header_segment(inner: &str) -> bool {
            // 이중·삼중 외곽 구간은 안쪽 여는 괄호를 벗긴 뒤 헤더 본문을 본다.
            let inner = inner
                .trim_start_matches(|c: char| c.is_whitespace() || close_of(c).is_some());
            for kind in ["별표", "별지", "서식"] {
                if let Some(rest) = inner.strip_prefix(kind) {
                    let rest = rest.trim_start();
                    let rest = rest.strip_prefix('제').map_or(rest, str::trim_start);
                    // 중첩 구간이 관련/개정 부기일 때만 헤더+부기 외곽으로
                    // 본다. "(별지 제1호서식 및 제10조(단서) 관련)"의 (단서)나
                    // 부등호 < 는 헤더 근거가 아니다.
                    let has_related_nested = inner.char_indices().any(|(i, c)| {
                        let Some(close) = close_of(c) else { return false };
                        let mut depth = 0i32;
                        for (j, d) in inner[i..].char_indices() {
                            if d == c {
                                depth += 1;
                            } else if d == close {
                                depth -= 1;
                                if depth == 0 {
                                    return related_or_revision(
                                        &inner[i..i + j + close.len_utf8()],
                                    );
                                }
                            }
                        }
                        false
                    });
                    // " - " 뒤가 조문 참조(제N조…)이고 다른 별표·별지·서식을
                    // 교차참조하지 않을 때만 헤더 근거다. "별표 1 - 별지 제2호서식
                    // 관련"·"별지 제2호서식 - 관련"은 헤더가 아니라 관련 부기다.
                    let dash_article_ref = inner.split_once(" - ").is_some_and(|(_, tail)| {
                        let tail = tail.trim_start();
                        tail.strip_prefix('제')
                            .and_then(|rest| rest.chars().next())
                            .is_some_and(|c| c.is_ascii_digit())
                            && !["별표", "별지", "서식"].iter().any(|k| tail.contains(k))
                    });
                    if rest.starts_with(|c: char| c.is_ascii_digit())
                        && (has_related_nested || dash_article_ref)
                    {
                        return true;
                    }
                }
            }
            false
        }
        // 제거할 관련/개정 괄호 구간 (시작, 끝) 바이트 범위. 동종 괄호끼리만
        // 균형 추적하므로 부기 안 부등호(<, >)가 소괄호 균형을 깨지 않는다
        // (적대 리뷰 BLK-1a). 보존 구간은 건너뛰고 안쪽을 계속 탐색한다.
        fn removable_segment(t: &str) -> Option<(usize, usize)> {
            for (i, c) in t.char_indices() {
                let Some(close) = close_of(c) else { continue };
                let mut depth = 0i32;
                let mut end = None;
                for (j, d) in t[i..].char_indices() {
                    if d == c {
                        depth += 1;
                    } else if d == close {
                        depth -= 1;
                        if depth == 0 {
                            end = Some(i + j + close.len_utf8());
                            break;
                        }
                    }
                }
                let Some(end) = end else { continue };
                let seg = &t[i..end];
                if !related_or_revision(seg) {
                    continue;
                }
                let inner = &seg[c.len_utf8()..seg.len() - close.len_utf8()];
                if is_header_segment(inner) {
                    continue;
                }
                return Some((i, end));
            }
            None
        }
        let mut t = title.trim().to_owned();
        while let Some((s, e)) = removable_segment(&t) {
            t.replace_range(s..e, " ");
        }
        t
    };
    static BARE_HEAD_RX: OnceLock<Regex> = OnceLock::new();
    static FIRST_RX: OnceLock<Regex> = OnceLock::new();
    static CONT_RX: OnceLock<Regex> = OnceLock::new();
    // 제목이 `[별표] ...` / `별지/별표` 처럼 번호 없는 단독 표기로 시작하면 번호 추측을 막고 unsure 처리.
    let bare = BARE_HEAD_RX.get_or_init(|| {
        Regex::new(r"^\s*[\[<(【〔（]?\s*(?:별표|별지|서식)\s*[\]>\)】〕）]?(?:\s*(?:/|·|\(|$)|\s+[^\d제\(])").unwrap()
    });
    if bare.is_match(&title) {
        return Vec::new();
    }
    let first_rx = FIRST_RX.get_or_init(|| {
        Regex::new(
            r"([\[<(【〔（]\s*)?(?P<k>별표|별지|서식)\s*(?:제\s*)?\(?\s*(?P<n>\d+)(?:\s*(?:호\s*의|의|-)\s*(?P<b>\d+))?\s*\)?(?:(?:\s*(?P<bad>[조항목년월일원%]))|(?:\s*호)?(?:\s*서식)?(?:\s*[\]>\)】〕）])?)",
        )
        .unwrap()
    });
    let cont_rx = CONT_RX.get_or_init(|| {
        Regex::new(
            r"^\s*(?:(?P<rng>~|∼|～|부터|내지|-)|(?P<sep>,|·|ㆍ|및))?\s*(?P<br>[\[<(【〔（]\s*)?(?:(?P<k>별표|별지|서식)\s*)?(?:제\s*)?\(?\s*(?P<n>\d+)(?:\s*(?:호\s*의|의|-)\s*(?P<b>\d+))?\s*\)?(?:(?:\s*(?P<bad>[조항목년월일원%]))|(?:\s*호)?(?:\s*서식)?(?:\s*[\]>\)】〕）])?)",
        )
        .unwrap()
    });
    let push_unique = |out: &mut Vec<(i64, Int)>, kd: i64, c: Int| {
        if !out.iter().any(|(ek, ec)| *ek == kd && *ec == c) {
            out.push((kd, c));
        }
    };
    let mut out: Vec<(i64, Int)> = Vec::new();
    let mut cursor = 0usize;
    while let Some(cap) = first_rx.captures(&title[cursor..]) {
        cursor += cap.get(0).unwrap().end();
        if cap.name("bad").is_some() {
            continue;
        }
        let mut kd = if &cap["k"] == "별표" { 1 } else { 2 };
        let Ok(n0) = cap["n"].parse::<i64>() else {
            return Vec::new();
        };
        let b0: i64 = match cap.name("b") {
            Some(m) => match m.as_str().parse::<i64>() {
                Ok(v) => v,
                Err(_) => return Vec::new(),
            },
            None => 0,
        };
        if n0 <= 0 || n0 > 2000 || b0 > 999 {
            // 범위 밖 큰 별표 번호는 잘린 코드로 오인하지 않고 unsure 처리한다 (#634).
            return Vec::new();
        }
        push_unique(&mut out, kd, Int::Small(n0 * 1000 + b0));
        let mut prev_main: Option<i64> = if b0 == 0 { Some(n0) } else { None };
        while let Some(cc) = cont_rx.captures(&title[cursor..]) {
            let rng = cc.name("rng").map(|m| m.as_str());
            let sep = cc.name("sep");
            let adj_bracket_kw = cc.name("br").is_some() && cc.name("k").is_some();
            if rng.is_none() && sep.is_none() && !adj_bracket_kw {
                break;
            }
            if rng == Some("-") && cc.name("k").is_none() {
                break;
            }
            cursor += cc.get(0).unwrap().end();
            if cc.name("bad").is_some() {
                break;
            }
            let next_kd = match cc.name("k").map(|m| m.as_str()) {
                Some("별표") => 1,
                Some(_) => 2,
                None => kd,
            };
            if next_kd != kd {
                kd = next_kd;
                prev_main = None;
            }
            let Ok(n) = cc["n"].parse::<i64>() else {
                return Vec::new();
            };
            let b: i64 = match cc.name("b") {
                Some(m) => match m.as_str().parse::<i64>() {
                    Ok(v) => v,
                    Err(_) => return Vec::new(),
                },
                None => 0,
            };
            if n <= 0 || n > 2000 || b > 999 {
                return Vec::new();
            }
            if rng.is_some() && b == 0 {
                if let Some(p) = prev_main {
                    if n > p && n - p <= 100 {
                        for k in (p + 1)..=n {
                            push_unique(&mut out, kd, Int::Small(k * 1000));
                        }
                        prev_main = Some(n);
                        continue;
                    }
                    if n > p && n - p > 100 {
                        return Vec::new();
                    }
                }
            }
            push_unique(&mut out, kd, Int::Small(n * 1000 + b));
            prev_main = if b == 0 { Some(n) } else { None };
        }
    }
    out
}

/// `strict` 면 XML 을 roxmltree 로 읽는다(적격성 검사가 lxml 에 더 가깝고 느리다).
pub fn parse_law_bytes(path: &str, raw: &[u8], is_ctx: bool, part: Option<(i64, i64)>, strict: bool) -> R<Law> {
    Ok(parse_law_bytes_report(path, raw, is_ctx, part, strict).map_err(|e| e.message)?.law)
}

/// `parse_law_bytes` 와 같고, 손상 수리 사실을 함께 돌려준다. 실패해도 시도한 수리는 오류에 실린다.
pub fn parse_law_bytes_report(
    path: &str,
    raw: &[u8],
    is_ctx: bool,
    part: Option<(i64, i64)>,
    strict: bool,
) -> Result<Parsed, ParseFailure> {
    // 수리 뒤의 어느 단계에서 실패해도(다시 읽기 포함) 수리 사실이 오류에서 사라지지 않게 한다.
    let attempted = std::cell::Cell::new(Repairs::default());
    parse_law_bytes_inner(path, raw, is_ctx, part, strict, &attempted).map_err(|message| ParseFailure {
        message,
        repairs: attempted.get(),
    })
}

fn parse_law_bytes_inner(
    path: &str,
    raw: &[u8],
    is_ctx: bool,
    part: Option<(i64, i64)>,
    strict: bool,
    attempted: &std::cell::Cell<Repairs>,
) -> R<Parsed> {
    // 샤드 지정 오류는 조문을 다 읽기 전에 알린다(#763).
    if let Some((k, n)) = part {
        if n <= 0 || k < 0 || k >= n {
            return Err(format!("invalid --part {k}/{n}: expected 0 <= K < N and N > 0"));
        }
    }
    let decoded = decode(raw)?;
    let s = dom::normalize_eol(&decoded);
    let sanitized;
    let doc = match Dom::parse(&s, strict) {
        Ok(d) => d,
        // 깊이 상한 거부는 수리로 우회하지 않는다: sanitize 가 엔티티 참조를 이스케이프하면
        // 깊은 엔티티 문서가 오류 대신 글자로 조용히 강등된다(#15 BLK-1).
        Err(e) if !strict && !e.contains("nested too deeply") => {
            let (fixed, r) = sanitize_xml_lossy_report(&s);
            if r.is_empty() {
                // 고칠 것이 없었으면 다시 읽을 필요가 없다: 원래 오류를 그대로 돌려준다
                return Err(e);
            }
            // 다시 읽기에 실패해도 시도한 수리가 오류 레코드에 남는다.
            attempted.set(r);
            sanitized = fixed;
            match Dom::parse(&sanitized, false) {
                Ok(d) => d,
                Err(_) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    };
    let root = doc.root();

    let mut info = None;
    for t in INFO_TAGS {
        info = find(root, t);
        if info.is_some() {
            break;
        }
    }
    if info.is_none() {
        for t in INFO_TAGS {
            info = find_desc(root, t);
            if info.is_some() {
                break;
            }
        }
    }
    let has_info = info.is_some();
    let info_tag_is_basic = info.map_or(false, |i| is_tag(&i, "기본정보"));
    let info = Some(info.unwrap_or(root));
    let mut org = first(info, &["지자체기관명"], true);
    if org.is_empty() && !is_tag(&root, "법령") {
        org = first(info, &["소관부처명"], true);
    }
    if org.is_empty() && !is_tag(&root, "법령") {
        org = first(Some(root), &["지자체기관명", "소관부처명"], !has_info || !info_tag_is_basic);
    }
    let or_root = |tags: &[&str]| {
        let v = first(info, tags, true);
        if !v.is_empty() {
            v
        } else if !has_info {
            first(Some(root), tags, true)
        } else {
            String::new()
        }
    };
    let mut id = or_root(ID_TAGS);
    let has_explicit_id = !id.is_empty();
    if id.is_empty() {
        id = splitext_stem(basename(path)).to_string();
    }
    let mut law = Law {
        file: basename(path).to_string(),
        sha256: hex(&Sha256::digest(raw)),
        id,
        name: or_root(NAME_TAGS),
        kind: or_root(KIND_TAGS),
        effective: or_root(EFF_TAGS),
        prom_date: prom_date_of(info),
        org,
        articles: vec![],
        // 여러 개정문이 실린 문서에서 앞의 개정 내용을 잃지 않는다. 하위 요소 뒤의 글(tail)도 읽는다 (#843).
        amendment: {
            let parts: Vec<String> = iter_tag(root, "개정문내용")
                .map(|x| strip(&x.full_text()).to_string())
                .filter(|t| !t.is_empty())
                .collect();
            parts.join("\n")
        },
        roundtrip_checked: 0,
        roundtrip_ok: 0,
        structure: "",
        eff_clause: None,
        addendum: String::new(),
        addendum_date: String::new(),
        base_date: String::new(),
        add_signals: None,
        annex_known: false,
        annex_unsure: false,
        annexes: vec![],
        expiry: expiry::Expiry::empty(),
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
        doc_stats: None,
        alias_text: None,
        skipped_checks: Vec::new(),
    };

    let jm = find(root, "조문");
    let mut units: Vec<El> = jm.map(|j| findall(j, "조문단위").collect()).unwrap_or_default();
    if units.is_empty() {
        units = iter_tag(root, "조문단위").collect();
    }
    if units.is_empty() {
        units = iter_tag(jm.unwrap_or(root), "조").collect();
    }
    let structured: Vec<El> = units.iter().copied().filter(|u| find(*u, "조문번호").is_some()).collect();
    if !structured.is_empty() {
        for u in structured {
            let yn = txt(u, "조문여부");
            if !(yn == "조문" || yn.is_empty() || yn == "Y") {
                continue;
            }
            let no = txt(u, "조문번호");
            let code = if no.chars().count() == 6 && no.chars().all(is_decimal) && txt(u, "조문가지번호").is_empty() {
                // 자치법규: 000102 = 제1조의2
                let cut = no.char_indices().nth(4).unwrap().0;
                let hi = py_int(&no[..cut])?;
                let lo = py_int(&no[cut..])?;
                let hs = match hi { Int::Small(v) => v.to_string(), Int::Big(s) => s };
                let ls = match lo { Int::Small(0) => String::new(), Int::Small(v) => v.to_string(), Int::Big(s) => s };
                artnum(&hs, &ls)?
            } else {
                artnum(&no, &txt(u, "조문가지번호"))?
            };
            let mut body = txt(u, "조문내용");
            if body.is_empty() {
                body = txt(u, "조내용");
            }
            let has_hang = find(u, "항").is_some();
            let has_ho = find(u, "호").is_some();
            if strip(&body).is_empty() && !has_hang && !has_ho {
                continue;
            }
            let note = txt(u, "조문참고자료");
            let nd = note_date(&note);
            let nds = if note.contains('헌') { note_detc(&note) } else { vec![] };
            if !has_hang && !has_ho && !body.is_empty() {
                let mut fa = articles_from_text(&body)?;
                if fa.len() == 1 && fa[0].code == code {
                    let f = fa.pop().unwrap();
                    let mut title = txt(u, "조제목");
                    if title.is_empty() {
                        title = f.title;
                    }
                    let art = Art {
                        code: code.clone(),
                        title,
                        text: f.text,
                        deleted: f.deleted,
                        paras: f.paras,
                        effective: Some(txt(u, "조문시행일자")),
                        note_date: if nd.is_empty() { None } else { Some(nd.clone()) },
                        note_detc: nds.clone(),
                        fine_text: None,
                        no_sem: false,
                        no_sem_paras: false,
                        own_name: None,
                    };
                    if roundtrip(u, &art) {
                        law.articles.push(art);
                        law.roundtrip_checked += 1;
                        law.roundtrip_ok += 1;
                        continue;
                    }
                }
            }
            let mut title = txt(u, "조문제목");
            if title.is_empty() {
                title = txt(u, "조제목");
            }
            let mut art = Art {
                code,
                title,
                deleted: deleted(&body),
                text: body,
                paras: vec![],
                effective: Some(txt(u, "조문시행일자")),
                note_date: if nd.is_empty() { None } else { Some(nd) },
                note_detc: nds,
                fine_text: None,
                no_sem: false,
                no_sem_paras: false,
                own_name: None,
            };
            let mut next_dflt: i64 = 1;
            for h in findall(u, "항") {
                let hn = txt(h, "항번호");
                let ptxt = txt(h, "항내용");
                let dflt = next_dflt.max(art.paras.len() as i64 + 1);
                let no = if !hn.is_empty() { circled(prefix_chars(&hn, 1), dflt) } else { dflt };
                next_dflt = next_dflt.max(no.saturating_add(1));
                let del = deleted(strip_lead_circled(&ptxt));
                let items = items_of(h)?;
                art.paras.push(Para { no: Int::Small(no), text: ptxt, items, deleted: del });
            }
            if art.paras.is_empty() {
                // 항 없이 호가 조문 바로 아래
                let items = items_of(u)?;
                if !items.is_empty() {
                    art.paras.push(Para { no: Int::Small(0), text: String::new(), items, deleted: false });
                }
            }
            let ok = roundtrip(u, &art);
            law.articles.push(art);
            law.roundtrip_checked += 1;
            law.roundtrip_ok += ok as i64;
        }
        law.structure = "xml";
    } else {
        let joined: Vec<String> = root
            .descendants()
            .filter(|x| tag_in(x, &["조문내용", "조내용", "본문"]))
            .filter_map(|x| text(x).map(|t| t.to_string()))
            .collect();
        law.articles = articles_from_text(&joined.join("\n"))?;
        law.structure = "text";
    }

    let mut make_skel = is_ctx;
    let mut keep_mirror_body = false;
    if !make_skel {
        if let Some((k, n)) = part {
            if !law.id.is_empty() {
                let r = part_bucket(&law.name, n)?;
                make_skel = r != k;
                if make_skel
                    && matches!(norm(&law.name).as_str(), "소득세법" | "조세특례제한법")
                    && part_bucket("지방세특례제한법", n)? == k
                {
                    // 지방세특례제한법이 속한 샤드에서 국세 대응 검사(mirrors.jsonl)가 가능하도록 조문 본문을 보존한다 (#561).
                    keep_mirror_body = true;
                }
            }
        }
    }
    // 시행일·유효기간 조항(민법 제157조·제160조, #221)
    if !make_skel {
        law.eff_clause = own_eff_clause(root, info, &law.effective);
    }
    // 원문 XML 은 마지막 제정·전부개정 뒤의 부칙만 싣는다: 가장 이른 부칙 공포일이 지금 조 번호 체계의 시작일 (#208)
    let mut base_date: Option<String> = None;
    for u in iter_tag(root, "부칙단위") {
        let d = ascii_digits(&txt(u, "부칙공포일자"));
        if d.len() == 8 && base_date.as_ref().map_or(true, |b| d < *b) {
            base_date = Some(d);
        }
    }
    law.base_date = base_date.unwrap_or_default();
    // 부칙: 가장 최근 것만
    if !make_skel {
        let mut best: Option<(String, String)> = None;
        // 부칙의 문언 신호(#142)는 모든 부칙에서 뽑는다 (옛 부칙 포함)
        let mut sigs: Vec<(Option<String>, signals::Signal)> = Vec::new();
        let mut seen_addenda: std::collections::HashSet<(Option<String>, String)> = std::collections::HashSet::new();
        for u in iter_tag(root, "부칙단위") {
            let d = ascii_digits(&txt(u, "부칙공포일자"));
            let parts: Vec<String> = iter_tag(u, "부칙내용").filter_map(|x| text(x).map(|t| t.to_string())).collect();
            let body = parts.join("\n");
            if !body.is_empty() {
                // 공포일자가 없거나 깨진 부칙은 날짜 모름(None)으로 구분한다. 빈 문자열로 뭉개지 않는다 (#843).
                let d_opt = d8(&txt(u, "부칙공포일자"))
                    .filter(|z| valid_ymd(*z))
                    .map(|z| format!("{:04}{:02}{:02}", z[0], z[1], z[2]));
                // 같은 부칙이 중복으로 실리면 신호도 한 번만 싣는다 (#843).
                if seen_addenda.insert((d_opt.clone(), body.clone())) {
                    for g in signals::text_signals(&body) {
                        sigs.push((d_opt.clone(), g));
                    }
                }
                let cand = (d, body);
                if best.as_ref().map_or(true, |b| cand > *b) {
                    best = Some(cand);
                }
            }
        }
        law.add_signals = Some(sigs);
        if let Some((d, b)) = best {
            law.addendum = b;
            law.addendum_date = d;
        }
    }
    // 별표단위는 자손까지 수집하므로, 래퍼가 직계 자식이 아니거나 래퍼 없이 단위만 있어도
    // 목록을 아는 것이다. 직계 자식만 보면 수집된 목록이 있는데도 소비자 별표 인용
    // 검사가 통째로 빠진다 (#15). 래퍼도 단위도 없으면 목록 자체를 모른다.
    law.annex_known =
        find_desc(root, "별표").is_some() || iter_tag(root, "별표단위").next().is_some();
    let has_ordin_info = find(root, "자치법규기본정보").is_some() || find_desc(root, "자치법규기본정보").is_some();
    for u in iter_tag(root, "별표단위") {
        let kd = match txt(u, "별표구분").as_str() {
            "별표" => 1,
            "별지" | "서식" => 2,
            _ => 0,
        };
        let title_raw = txt(u, "별표제목");
        let parsed_title = if has_ordin_info { parse_annex_title(&title_raw) } else { Vec::new() };
        if !(has_ordin_info && !parsed_title.is_empty())
            && (kd == 0
                || !annex_number_valid(&txt(u, "별표번호"), &txt(u, "별표가지번호"))
                // 0000인데 제목이 번호 있는 별표를 가리키면 표준 무번호가 아니다.
                || (annex_number_is_zero(&txt(u, "별표번호"))
                    && !parse_annex_title(&title_raw).is_empty()))
        {
            // 구분·번호를 확정 못 해 버려지는 단위. unsure 없이 버리면 본문 별표 인용이
            // 목록에 없는 것으로 A등급 단정된다 (#15).
            law.annex_unsure = true;
            continue;
        }
        let code = artnum(&txt(u, "별표번호"), &txt(u, "별표가지번호"))?;
        if has_ordin_info && !parsed_title.is_empty() {
            let text = if make_skel {
                String::new()
            } else {
                let body = txt(u, "별표내용");
                if body.contains("과태료") || title_raw.contains("과징금") { body } else { String::new() }
            };
            let title_out = if make_skel { String::new() } else { title_raw };
            for (idx, (pkd, pcode)) in parsed_title.into_iter().enumerate() {
                law.annexes.push(Annex {
                    kind: pkd,
                    code: pcode,
                    title: if idx == 0 { title_out.clone() } else { String::new() },
                    text: if idx == 0 { text.clone() } else { String::new() },
                });
            }
            continue;
        }
        if has_ordin_info {
            law.annex_unsure = true;
        }
        if make_skel {
            law.annexes.push(Annex { kind: kd, code, title: String::new(), text: String::new() });
        } else {
            let body = txt(u, "별표내용");
            let text = if body.contains("과태료") || title_raw.contains("과징금") { body } else { String::new() };
            law.annexes.push(Annex { kind: kd, code, title: title_raw, text });
        }
    }
    if law.annex_known
        && iter_tag(root, "별표단위").next().is_none()
        && iter_tag(root, "별표").any(|w| {
            w.children().any(|c| c.is_elem()) || !strip(&w.full_text()).is_empty()
        })
    {
        // 래퍼 안에 단위 없이 본문·타 요소만 있으면 빈 목록으로 단정할 수 없다.
        law.annex_unsure = true;
    }
    law.expiry = if make_skel {
        expiry::Expiry::empty()
    } else {
        expiry::expiry_clauses(root, info, &law.articles, &units)
    };
    if !has_info
        && !has_explicit_id
        && law.name.is_empty()
        && law.kind.is_empty()
        && law.effective.is_empty()
        && law.articles.is_empty()
        && law.annexes.is_empty()
        && law.addendum.is_empty()
        && law.amendment.is_empty()
    {
        return Err("empty root XML: no law metadata or articles".into());
    }
    if make_skel && !law.id.is_empty() {
        if keep_mirror_body {
            law.context = true;
            law.addendum = String::new();
            law.roundtrip_checked = 0;
            law.roundtrip_ok = 0;
            for x in law.annexes.iter_mut() {
                x.text = String::new();
            }
        } else {
            skeleton(&mut law);
        }
    }
    Ok(Parsed { law, repairs: attempted.get() })
}

mod md5 {
    use md5::{Digest, Md5};
    /// `int(hashlib.md5(b).hexdigest()[:8], 16)`
    pub fn compute_hex8(b: &[u8]) -> u32 {
        let d = Md5::digest(b);
        u32::from_be_bytes([d[0], d[1], d[2], d[3]])
    }
}

// ------------------------------------------------------------ JSON (serde_json + Python 호환 구분자)

/// Python `json.dumps(..., ensure_ascii=False)` 와 동일한 `, ` / `: ` 구분자를 쓰는 포매터.
pub struct PyJsonFormatter;

impl serde_json::ser::Formatter for PyJsonFormatter {
    fn begin_array_value<W>(&mut self, writer: &mut W, first: bool) -> std::io::Result<()>
    where
        W: ?Sized + std::io::Write,
    {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W>(&mut self, writer: &mut W, first: bool) -> std::io::Result<()>
    where
        W: ?Sized + std::io::Write,
    {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W>(&mut self, writer: &mut W) -> std::io::Result<()>
    where
        W: ?Sized + std::io::Write,
    {
        writer.write_all(b": ")
    }
}

/// 정규 `serde::Serialize` 값을 Python 호환 JSON 문자열로 직렬화하여 `out` 에 덧붙인다.
pub fn write_py_json<T: Serialize + ?Sized>(out: &mut String, val: &T) {
    let mut buf = Vec::new();
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, PyJsonFormatter);
    val.serialize(&mut ser).expect("infallible Law/JSON serialization");
    let encoded = std::str::from_utf8(&buf).expect("serde_json always emits UTF-8");
    out.push_str(encoded);
}

pub fn json_str(out: &mut String, s: &str) {
    write_py_json(out, s);
}

fn ascii_digits(s: &str) -> String {
    s.chars()
        .filter_map(|c| decimal_value(c).and_then(|d| char::from_digit(d, 10)))
        .collect()
}

fn d8(s: &str) -> Option<[i64; 3]> {
    let digits = ascii_digits(s);
    if digits.len() == 8 {
        let y: i64 = digits[0..4].parse().ok()?;
        let m: i64 = digits[4..6].parse().ok()?;
        let d: i64 = digits[6..8].parse().ok()?;
        Some([y, m, d])
    } else {
        None
    }
}

/// 달력에 있는 날짜인가 (연도 1 이상, 그 달의 일수 이하).
fn valid_ymd(z: [i64; 3]) -> bool {
    z[0] >= 1 && (1..=12).contains(&z[1]) && (1..=signals::days_in(z[0], z[1])).contains(&z[2])
}

/// 기본정보의 공포일자·발령일자를 `YYYYMMDD` 로. 없거나 달력에 없으면 빈 문자열 (#843).
fn prom_date_of(info: Option<El>) -> String {
    match d8(&first(info, &["공포일자", "발령일자"], true)).filter(|z| valid_ymd(*z)) {
        Some(z) => format!("{:04}{:02}{:02}", z[0], z[1], z[2]),
        None => String::new(),
    }
}

fn eff_unit(u: &str) -> &'static str {
    match u {
        "일" => "days",
        "개월" | "월" => "months",
        _ => "years",
    }
}

struct EffRx {
    eff_n: Regex,
    eff_p: Regex,
    eff_d: Regex,
    valid: Regex,
    add_head: Regex,
    add_other: Regex,
    add_seg: Regex,
    ws: Regex,
}

fn eff_rx() -> &'static EffRx {
    static R: OnceLock<EffRx> = OnceLock::new();
    R.get_or_init(|| {
        let subj = r"이\s*(?:법률|법|영|규칙|조례|훈령|예규|고시|규정|지침|령|공고|지시|요령|기준)(?:은|는)";
        EffRx {
            eff_n: Regex::new(&format!(r"{subj}\s*(?:공포|발령)(?:한\s*날|일)?\s*(?:후|로부터|부터)\s*(\d+)\s*(일|개월|월|년)\s*(?:이|가)?\s*(?:경과한|지난)\s*날\s*(?:부터|로부터)\s*시행한다")).unwrap(),
            eff_p: Regex::new(&format!(r"{subj}\s*(?:공포|발령)한\s*날\s*(?:부터|로부터)\s*시행한다")).unwrap(),
            eff_d: Regex::new(&format!(r"{subj}\s*(\d{{4}})\s*[년.]\s*(\d{{1,2}})\s*[월.]\s*(\d{{1,2}})\s*일?\.?\s*(?:부터|로부터)\s*시행한다")).unwrap(),
            valid: Regex::new(&format!(r"{subj}\s*(공포|발령|시행)한\s*날\s*(?:부터|로부터)\s*(\d+)\s*(일|개월|월|년)\s*간?\s*(?:효력을\s*가진다|유효하다)")).unwrap(),
            add_head: Regex::new(r"^\s*부\s*칙\s*(?:<[^>]*>|\((?:제\s*\d|개정)[^)]*\))?\s*").unwrap(),
            add_other: Regex::new(r"^\s*부\s*칙\s*\((.*)").unwrap(),
            add_seg: Regex::new(r"부\s*칙\s*[<(（]").unwrap(),
            ws: Regex::new(r"\s+").unwrap(),
        }
    })
}

fn is_add_other(body: &str) -> bool {
    let x = eff_rx();
    if let Some(c) = x.add_other.captures(body) {
        let rest = c.get(1).map_or("", |g| g.as_str());
        if rest.starts_with("개정") {
            return false;
        }
        if let Some(r) = rest.strip_prefix('제') {
            let r = r.trim_start();
            if r.chars().next().map_or(false, |ch| ch.is_ascii_digit()) {
                return false;
            }
        }
        return true;
    }
    false
}

fn own_eff_clause(root: El, info: Option<El>, effective: &str) -> Option<EffClause> {
    let prom = d8(&first(info, &["공포일자", "발령일자"], true))?;
    let pno_raw = ascii_digits(&first(info, &["공포번호", "발령번호"], true));
    let pno = pno_raw.trim_start_matches('0');
    let eff = d8(effective)?;
    if eff[0] == 9999 {
        return None;
    }
    let x = eff_rx();
    let has_ordin_info = iter_tag(root, "자치법규기본정보").next().is_some();
    let mut body: Option<String> = None;
    for u in root.descendants() {
        let is_unit = is_tag(&u, "부칙단위");
        let is_add = is_tag(&u, "부칙");
        if !is_unit && !is_add {
            continue;
        }
        if find(u, "부칙공포일자").is_none() {
            continue;
        }
        if d8(&txt(u, "부칙공포일자")) != Some(prom) {
            continue;
        }
        let parts: Vec<String> = iter_tag(u, "부칙내용").filter_map(|n| text(n).map(|s| s.to_string())).collect();
        let c = parts.join("\n");
        if is_add && find(u, "부칙단위").is_none() && has_ordin_info {
            let mut starts: Vec<usize> = x.add_seg.find_iter(&c).map(|m| m.start()).collect();
            if starts.first().copied() != Some(0) {
                starts.insert(0, 0);
            }
            let mut segs: Vec<&str> = Vec::new();
            for w in starts.windows(2) {
                let s = &c[w[0]..w[1]];
                if !s.trim().is_empty() {
                    segs.push(s);
                }
            }
            if let Some(&last_s) = starts.last() {
                let s = &c[last_s..];
                if !s.trim().is_empty() {
                    segs.push(s);
                }
            }
            body = Some(segs.last().map_or(c.as_str(), |s| *s).to_string());
        } else {
            let bno_raw = ascii_digits(&txt(u, "부칙공포번호"));
            if bno_raw.trim_start_matches('0') == pno {
                body = Some(c);
            }
        }
    }
    let body = body?;
    if is_add_other(&body) {
        return None;
    }
    let stripped = x.add_head.replace(body.trim(), "");
    let flat = x.ws.replace_all(&stripped, " ").into_owned();
    let mut out = EffClause {
        prom,
        eff,
        form: None,
        n: None,
        unit: None,
        date: None,
        proviso: None,
        text: None,
        valid: None,
    };
    let mut matched: Option<(usize, usize)> = None;
    if let Some(m) = x.eff_n.captures(&flat) {
        let g0 = m.get(0).unwrap();
        if flat[..g0.start()].chars().count() < 40 {
            if let Some(n) = m.get(1).and_then(|g| g.as_str().parse::<i64>().ok()).filter(|&n| n > 0 && n <= 10_000) {
                out.form = Some("elapsed");
                out.n = Some(n);
                out.unit = Some(eff_unit(m.get(2).unwrap().as_str()));
                matched = Some((g0.start(), g0.end()));
            }
        }
    }
    if out.form.is_none() {
        let mut try_p = true;
        if let Some(m) = x.eff_d.captures(&flat) {
            let g0 = m.get(0).unwrap();
            if flat[..g0.start()].chars().count() < 40 {
                let y: i64 = m.get(1).unwrap().as_str().parse().unwrap_or(0);
                let mo: i64 = m.get(2).unwrap().as_str().parse().unwrap_or(0);
                let d: i64 = m.get(3).unwrap().as_str().parse().unwrap_or(0);
                try_p = false;
                if 1 <= y && 1 <= d && d <= signals::days_in(y, mo) {
                    out.form = Some("date");
                    out.date = Some([y, mo, d]);
                    matched = Some((g0.start(), g0.end()));
                }
            }
        }
        if try_p {
            if let Some(m) = x.eff_p.find(&flat) {
                if flat[..m.start()].chars().count() < 40 {
                    out.form = Some("prom");
                    matched = Some((m.start(), m.end()));
                }
            }
        }
    }
    if let Some((ms, me)) = matched {
        let tail: String = flat[me..].chars().take(8).collect();
        out.proviso = Some(tail.contains("다만"));
        out.text = Some(flat[ms..me].to_string());
    }
    if let Some(v) = x.valid.captures(&flat) {
        // 숫자 오버플로나 0이 거짓 validityExpired 로 번지지 않도록 양수 상한 내에서만 채택한다 (#634).
        if let Some(n) = v.get(2).and_then(|g| g.as_str().parse::<i64>().ok()).filter(|&n| n > 0 && n <= 10_000) {
            out.valid = Some(EffValid {
                from: v.get(1).unwrap().as_str().to_string(),
                n,
                unit: eff_unit(v.get(3).unwrap().as_str()),
                text: v.get(0).unwrap().as_str().to_string(),
            });
        }
    }
    if out.form.is_some() || out.valid.is_some() {
        Some(out)
    } else {
        None
    }
}

/// 법령 dict 를 정규 `serde::Serialize` 를 통해 JSON 으로 직렬화한다 (키 순서·구분자는 파이썬과 같다).
pub fn write_law(out: &mut String, l: &Law) {
    write_py_json(out, l);
}

#[cfg(test)]
mod heading_tests {
    use super::{articles_from_text, Int};

    #[test]
    fn chapter_heading_lines_are_removed() {
        // #318: 장·절 표제 행("제2장 조직" 등)은 조가 아니다
        let arts = articles_from_text("제1조(목적) 이 규정을 둔다.\n제2장 조직\n제2조(소장) ① 가.").unwrap();
        let codes: Vec<Int> = arts.iter().map(|a| a.code.clone()).collect();
        assert_eq!(codes, vec![Int::Small(1000), Int::Small(2000)]);
        assert_eq!(arts[0].text, "제1조(목적) 이 규정을 둔다.");
        // 연속된 표제도 제거: "제3장  운  영"·"제1절  도서관자료 수집" 뒤의 제3조가 온전히 살아남는다
        let arts = articles_from_text("제3장  운  영\n제1절  도서관자료 수집\n제3조(자료의 수집) 가.").unwrap();
        let codes: Vec<Int> = arts.iter().map(|a| a.code.clone()).collect();
        assert_eq!(codes, vec![Int::Small(3000)]);
        assert_eq!(arts[0].title, "자료의 수집");
        // 중간 인용('제2장의', '제2편제1장')은 표제가 아니다: 장·절 뒤에 공백이 없으면 제거하지 않는다
        let arts = articles_from_text("제1조(준용) 제2장의 규정을 준용한다.").unwrap();
        assert_eq!(arts[0].text, "제1조(준용) 제2장의 규정을 준용한다.");
        // '제2장 내지 제5장' 인용 구간은 표제가 아닌 본문이다
        let arts = articles_from_text("제1조(목적) 가.\n제2장 내지 제5장의 규정은 준용한다.\n제2조(소장) ① 나.").unwrap();
        let codes: Vec<Int> = arts.iter().map(|a| a.code.clone()).collect();
        assert_eq!(codes, vec![Int::Small(1000), Int::Small(2000)]);
        assert!(arts[0].text.contains("제2장 내지 제5장"), "{}", arts[0].text);
    }

    #[test]
    fn chapter_citation_body_lines_are_preserved() {
        let arts = articles_from_text(
            "제1조(목적) 가.\n제2장 및 제3장의 규정에 따른 서류를 제출하여야 한다.\n제2조(소장) ① 나.",
        )
        .unwrap();
        assert!(arts[0].text.contains("제2장 및 제3장의 규정에 따른 서류를 제출하여야 한다."), "{}", arts[0].text);

        let arts = articles_from_text(
            "제1조(목적) 가.\n제2장 제1절의 규정에 따른 서류를 제출하여야 한다.\n제2조(소장) ① 나.",
        )
        .unwrap();
        assert!(arts[0].text.contains("제2장 제1절의 규정에 따른 서류를 제출하여야 한다."), "{}", arts[0].text);

        let arts = articles_from_text(
            "제1조(목적) 가.\n제2장 조직에 관한 사항은 별표와 같다.\n제2조(소장) ① 나.",
        )
        .unwrap();
        assert!(arts[0].text.contains("제2장 조직에 관한 사항은 별표와 같다."), "{}", arts[0].text);

        // 접속어가 든 실제 표제는 계속 제거한다.
        let arts = articles_from_text("제1조(목적) 가.\n제2장 조직 및 운영\n제2조(소장) ① 나.").unwrap();
        assert_eq!(arts[0].text, "제1조(목적) 가.");

        // 문장 끝에 개정 연혁 태그가 붙은 서술형 본문 행도 보존한다 (#550).
        let arts = articles_from_text(
            "제1조(목적) 가.\n제2장 조직에 관한 사항은 별표와 같다. <개정 2024. 1. 1.>\n제2조(소장) ① 나.",
        )
        .unwrap();
        assert!(arts[0].text.contains("제2장 조직에 관한 사항은 별표와 같다. <개정 2024. 1. 1.>"), "{}", arts[0].text);

        let arts = articles_from_text(
            "제1조(목적) 가.\n제2장 조직에 관한 사항은 별표와 같다. [전문개정 2024. 1. 1.]\n제2조(소장) ① 나.",
        )
        .unwrap();
        assert!(arts[0].text.contains("제2장 조직에 관한 사항은 별표와 같다. [전문개정 2024. 1. 1.]"), "{}", arts[0].text);

        // 개정 연혁 태그가 붙은 실제 표제는 계속 제거한다.
        let arts = articles_from_text("제1조(목적) 가.\n제2장 조직 및 운영 <개정 2024. 1. 1.>\n제2조(소장) ① 나.").unwrap();
        assert_eq!(arts[0].text, "제1조(목적) 가.");
    }

    #[test]
    fn chapter_citation_body_lines_in_extra_shapes_are_preserved() {
        // #578: 편+장 결합, '또는' 병렬, '제N절' 병렬, 전각 괄호 꼬리표가 붙은 서술형 행을 보존한다.
        for line in [
            "제2편 제1장의 규정에 따른 서류",
            "제2장 또는 제3장의 규정에 따른 서류",
            "제3장 제1절 및 제2절에서 정하는 절차",
            "제2장 조직에 관한 사항은 별표와 같다. ＜개정 2024. 1. 1.＞",
            "제2장 조직에 관한 사항은 별표와 같다. （전문개정 2024. 1. 1.）",
            "제2장 조직에 관한 사항은 별표와 같다. 〔개정 2024. 1. 1.〕",
        ] {
            let text = format!("제1조(목적) 가.\n{line}\n제2조(소장) ① 나.");
            let arts = articles_from_text(&text).unwrap();
            assert!(arts[0].text.contains(line), "body line lost: {line} / {}", arts[0].text);
            assert_eq!(arts.len(), 2);
        }

        // 같은 모양의 정상 표제는 계속 제거한다.
        for heading in [
            "제2장 조직",
            "제2장 에너지",
            "제2장 제1절 조직",
            "제2장 조직 및 운영",
            "제2장 조직 및 운영 <개정 2024. 1. 1.>",
            "제2장 조직 및 운영 ＜개정 2024. 1. 1.＞",
        ] {
            let text = format!("제1조(목적) 가.\n{heading}\n제2조(소장) ① 나.");
            let arts = articles_from_text(&text).unwrap();
            assert_eq!(arts[0].text, "제1조(목적) 가.", "heading not removed: {heading}");
        }
    }
}

#[cfg(test)]
mod text_article_tests {
    use super::{articles_from_text, Int};

    #[test]
    fn citation_line_does_not_start_a_new_article() {
        let arts = articles_from_text(
            "제2조(벌칙) 다음 각 호의 어느 하나에 해당하는 자는 처벌한다.\n제5조 제1항을 위반한 자\n제3조(준용) 제1조의 규정을 준용한다.",
        )
        .unwrap();
        let codes: Vec<Int> = arts.iter().map(|a| a.code.clone()).collect();
        assert_eq!(codes, vec![Int::Small(2000), Int::Small(3000)]);
        assert!(arts[0].text.contains("제5조 제1항을 위반한 자"), "{}", arts[0].text);
    }

    #[test]
    fn date_lines_are_not_item_numbers() {
        let arts = articles_from_text(
            "제2조(시행) 다음 각 호의 구분에 따른다.\n2026. 1. 1.부터 시행하는 사항\n2027. 1. 1.부터 시행하는 사항",
        )
        .unwrap();
        assert_eq!(arts.len(), 1);
        assert!(arts[0].paras.iter().all(|p| p.items.is_empty()));
        assert!(arts[0].text.contains("2026. 1. 1.부터 시행하는 사항"), "{}", arts[0].text);
        assert!(arts[0].text.contains("2027. 1. 1.부터 시행하는 사항"), "{}", arts[0].text);
    }

    #[test]
    fn nested_parentheses_in_article_title_are_preserved() {
        let arts = articles_from_text("제1조(정의(용어)) 이 훈령에서 사용하는 용어는 다음과 같다.").unwrap();
        assert_eq!(arts[0].title, "정의(용어)");
    }

    #[test]
    fn untitled_article_starting_with_pronoun_or_particle_is_not_absorbed_as_citation() {
        let arts = articles_from_text(
            "제1조(목적) 이 영은 시험을 목적으로 한다.\n제2조 이 영은 공포한 날부터 시행한다.\n제3조(준용) 제1조의 규정을 준용한다.",
        )
        .unwrap();
        let codes: Vec<Int> = arts.iter().map(|a| a.code.clone()).collect();
        assert_eq!(codes, vec![Int::Small(1000), Int::Small(2000), Int::Small(3000)]);
        assert_eq!(arts[1].title, "");
        assert!(arts[1].text.contains("이 영은 공포한 날부터 시행한다."), "{}", arts[1].text);
    }

    #[test]
    fn year_month_date_and_unclosed_nested_title_preserve_body() {
        let arts = articles_from_text(
            "제1조(정의(용어) 이 훈령에서 사용하는 용어는 다음과 같다.\n2026. 1.부터 시행하는 사항\n제2조(보칙) 기타 사항을 정한다.",
        )
        .unwrap();
        let codes: Vec<Int> = arts.iter().map(|a| a.code.clone()).collect();
        assert_eq!(codes, vec![Int::Small(1000), Int::Small(2000)]);
        assert!(arts[0].paras.iter().all(|p| p.items.is_empty()));
        assert!(arts[0].text.contains("이 훈령에서 사용하는 용어는 다음과 같다."), "{}", arts[0].text);
        assert!(arts[0].text.contains("2026. 1.부터 시행하는 사항"), "{}", arts[0].text);
    }
}

#[cfg(test)]
mod json_tests {
    use super::{d8, json_str};

    #[test]
    fn json_str_matches_python_dumps() {
        // python3 -c 'import json; print(json.dumps("a\x08\x0c\x01\x1f\n\t\r\"\\가", ensure_ascii=False))'
        let mut s = String::new();
        json_str(&mut s, "a\u{8}\u{c}\u{1}\u{1f}\n\t\r\"\\가");
        assert_eq!(s, r#""a\b\f\u0001\u001f\n\t\r\"\\가""#);
    }

    #[test]
    fn d8_handles_unicode_decimal_digits_without_panic() {
        assert_eq!(d8("20260101"), Some([2026, 1, 1]));
        assert_eq!(d8("２０２６０１０１"), Some([2026, 1, 1]));
        assert_eq!(d8("２０26"), None);
    }

    #[test]
    fn addendum_dates_and_prom_no_normalize_unicode_decimals() {
        let xml = r#"<법령>
            <기본정보>
                <법령ID>999999</법령ID>
                <법령명_한글>전각시험법</법령명_한글>
                <시행일자>20240101</시행일자>
                <공포일자>20240101</공포일자>
                <공포번호>００１２３</공포번호>
            </기본정보>
            <부칙>
                <부칙단위>
                    <부칙공포일자>２０１００１０１</부칙공포일자>
                    <부칙공포번호>100</부칙공포번호>
                    <부칙내용>부칙 &lt;제100호, 2010.1.1.&gt; 이 법은 공포한 날부터 시행한다.</부칙내용>
                </부칙단위>
                <부칙단위>
                    <부칙공포일자>20240101</부칙공포일자>
                    <부칙공포번호>123</부칙공포번호>
                    <부칙내용>부칙 &lt;제123호, 2024.1.1.&gt; 이 법은 공포한 날부터 시행한다.</부칙내용>
                </부칙단위>
            </부칙>
        </법령>"#;
        let parsed = super::parse_law_bytes("999999.xml", xml.as_bytes(), false, None, false).unwrap();
        assert_eq!(parsed.base_date, "20100101");
        assert_eq!(parsed.addendum_date, "20240101");
        assert!(parsed.eff_clause.is_some());
    }

    #[test]
    fn admrul_extracts_ministry_or_school_org_while_statute_keeps_empty_org() {
        let school_xml = r#"<AdmRulService>
            <행정규칙기본정보>
                <행정규칙ID>2100997</행정규칙ID>
                <행정규칙명>학위수여 규정</행정규칙명>
                <행정규칙종류>학교규정</행정규칙종류>
                <발령일자>20251219</발령일자>
                <소관부처명>서울대학교</소관부처명>
            </행정규칙기본정보>
            <조문내용>제1조(목적) 이 규정은 학위수여 기준을 정함을 목적으로 한다.</조문내용>
        </AdmRulService>"#;
        let school = super::parse_law_bytes("1.xml", school_xml.as_bytes(), false, None, false).unwrap();
        assert_eq!(school.org, "서울대학교");

        let law_xml = r#"<법령>
            <기본정보>
                <법령ID>001234</법령ID>
                <법령명_한글>시험법</법령명_한글>
                <법종구분>법률</법종구분>
                <시행일자>20250101</시행일자>
                <소관부처명>법무부</소관부처명>
            </기본정보>
        </법령>"#;
        let law = super::parse_law_bytes("2.xml", law_xml.as_bytes(), false, None, false).unwrap();
        assert_eq!(law.org, "");
    }

    #[test]
    fn context_and_out_of_part_skeleton_reset_roundtrip_counts() {
        let xml = r#"<법령>
            <기본정보>
                <법령ID>001234</법령ID>
                <법령명_한글>왕복시험법</법령명_한글>
                <법종구분>법률</법종구분>
                <시행일자>20250101</시행일자>
            </기본정보>
            <조문>
                <조문단위>
                    <조문번호>1</조문번호>
                    <조문여부>조문</조문여부>
                    <조문내용>제1조(목적) 이 법은 왕복 검사를 시험함을 목적으로 한다.</조문내용>
                </조문단위>
                <조문단위>
                    <조문번호>2</조문번호>
                    <조문여부>조문</조문여부>
                    <조문내용>제2조(정의) 이 법에서 사용하는 용어의 뜻은 다음과 같다.</조문내용>
                </조문단위>
            </조문>
        </법령>"#;
        let full = super::parse_law_bytes("001234.xml", xml.as_bytes(), false, None, false).unwrap();
        assert!(!full.context);
        assert_eq!(full.roundtrip_checked, 2);
        assert_eq!(full.roundtrip_ok, 2);

        let ctx = super::parse_law_bytes("001234.xml", xml.as_bytes(), true, None, false).unwrap();
        assert!(ctx.context);
        assert_eq!(ctx.roundtrip_checked, 0);
        assert_eq!(ctx.roundtrip_ok, 0);

        let p0 = super::parse_law_bytes("001234.xml", xml.as_bytes(), false, Some((0, 2)), false).unwrap();
        let p1 = super::parse_law_bytes("001234.xml", xml.as_bytes(), false, Some((1, 2)), false).unwrap();
        assert_ne!(p0.context, p1.context);
        assert_eq!(p0.roundtrip_checked + p1.roundtrip_checked, 2);
        assert_eq!(p0.roundtrip_ok + p1.roundtrip_ok, 2);
    }

    #[test]
    fn ganada_supports_28_moks_geo_through_heo() {
        let xml = r#"<법령>
            <기본정보>
                <법령ID>006210</법령ID>
                <법령명_한글>목확장시험법</법령명_한글>
                <법종구분>법률</법종구분>
                <시행일자>20260101</시행일자>
            </기본정보>
            <조문>
                <조문단위>
                    <조문번호>1</조문번호>
                    <조문여부>조문</조문여부>
                    <조문내용>제1조(목록)</조문내용>
                    <항>
                        <항번호>①</항번호>
                        <항내용>① 다음 각 목과 같다.</항내용>
                        <호>
                            <호번호>1.</호번호>
                            <호내용>1. 항목</호내용>
                            <목><목번호>가.</목번호><목내용>가. 첫째</목내용></목>
                            <목><목번호>하.</목번호><목내용>하. 열넷째</목내용></목>
                            <목><목번호>거.</목번호><목내용>거. 열다섯째</목내용></목>
                            <목><목번호>허.</목번호><목내용>허. 스물여덟째</목내용></목>
                        </호>
                    </항>
                </조문단위>
            </조문>
        </법령>"#;
        let law = super::parse_law_bytes("006210.xml", xml.as_bytes(), false, None, false).unwrap();
        let subs = &law.articles[0].paras[0].items[0].subs;
        let nos: Vec<super::Int> = subs.iter().map(|s| s.no.clone()).collect();
        assert_eq!(nos, vec![super::Int::Small(1), super::Int::Small(14), super::Int::Small(15), super::Int::Small(28)]);
    }

    #[test]
    fn surface_forms_mok_numbers_fullwidth_title_and_missing_para_no_632() {
        // 1) 전각/중첩 괄호 조 제목과 공백 있는 가지호 번호(text 구조)
        let arts = super::articles_from_text(
            "제 1 조（정의（용어）） ① 다음 각 호에 따른다.\n2 의 1. 첫째 기준\n2의 2. 둘째 기준",
        )
        .unwrap();
        assert_eq!(arts.len(), 1);
        assert_eq!(arts[0].code, super::Int::Small(1000));
        assert_eq!(arts[0].title, "정의（용어）");
        let item_nos: Vec<super::Int> = arts[0].paras[0].items.iter().map(|i| i.no.clone()).collect();
        assert_eq!(item_nos, vec![super::Int::Small(2001), super::Int::Small(2002)]);

        // 2) 숫자/괄호/원문자/빈 목번호와 누락 항번호 중복 방지(XML 구조)
        let xml = r#"<법령>
            <기본정보>
                <법령ID>632001</법령ID>
                <법령명_한글>표기시험법</법령명_한글>
                <법종구분>법률</법종구분>
                <시행일자>20250101</시행일자>
            </기본정보>
            <조문>
                <조문단위>
                    <조문번호>1</조문번호>
                    <조문여부>조문</조문여부>
                    <조문내용>제1조(시험)</조문내용>
                    <항>
                        <항번호>②</항번호>
                        <항내용>② 첫째 항</항내용>
                        <호>
                            <호번호>1 의 2.</호번호>
                            <호내용>1 의 2. 가지호</호내용>
                            <목><목번호>1)</목번호><목내용>1) 숫자 목</목내용></목>
                            <목><목번호>(2)</목번호><목내용>(2) 괄호 숫자 목</목내용></목>
                            <목><목번호>①</목번호><목내용>① 원문자 목</목내용></목>
                            <목><목번호></목번호><목내용>빈 목번호</목내용></목>
                            <목><목번호>다.</목번호><목내용>다. 가나다 목</목내용></목>
                        </호>
                    </항>
                    <항>
                        <항번호></항번호>
                        <항내용>항번호가 비어 있는 후속 항</항내용>
                    </항>
                </조문단위>
            </조문>
        </법령>"#;
        let parsed = super::parse_law_bytes("632001.xml", xml.as_bytes(), false, None, false).unwrap();
        let art = &parsed.articles[0];
        assert_eq!(art.paras.len(), 2);
        assert_eq!(art.paras[0].no, super::Int::Small(2));
        // 앞 항이 ②일 때 누락된 둘째 항번호가 2로 중복되지 않고 3으로 배정된다.
        assert_eq!(art.paras[1].no, super::Int::Small(3));
        let item = &art.paras[0].items[0];
        assert_eq!(item.no, super::Int::Small(1002));
        let sub_nos: Vec<super::Int> = item.subs.iter().map(|s| s.no.clone()).collect();
        assert_eq!(
            sub_nos,
            vec![
                super::Int::Small(1),
                super::Int::Small(2),
                super::Int::Small(1),
                super::Int::Small(0),
                super::Int::Small(3),
            ]
        );
    }

    #[test]
    fn text_art_split_and_heading_boundaries_629() {
        // 1) '제N조 각 호/본문/단서/규정' 인용 행을 별도 조로 오분리하면 안 된다
        let text1 = concat!(
            "제1조(목적) 다음 각 호의 사항을 정한다.\n",
            "제5조 각 호의 어느 하나에 해당하는 경우\n",
            "제5조 본문에 따라 신고한다.\n",
            "제5조 규정에 따라 처리한다.\n",
            "제2조(적용) 제1조에 따른다."
        );
        let arts1 = super::articles_from_text(text1).unwrap();
        assert_eq!(arts1.len(), 2, "인용 행이 조로 오분리됨: {:?}", arts1.iter().map(|a| &a.code).collect::<Vec<_>>());
        assert!(arts1[0].text.contains("제5조 각 호의"));
        assert!(arts1[0].text.contains("제5조 본문에"));
        assert!(arts1[0].text.contains("제5조 규정에"));

        // 2) 명사구·마침표 없는 장·절 인용 보존 + 가지번호·관·복합 표제 제거
        let text2 = concat!(
            "제1장 총칙\n",
            "제1조(범위) 다음 서류를 제출한다.\n",
            "제2장 및 제3장 외의 규정에 따른 서류\n",
            "제2장 규정 적용 대상\n",
            "제2장 각 조의 적용\n",
            "제2장 규정을 적용한다\n",
            "제2장의2 조직\n",
            "제1관 보칙\n",
            "제2장제1절 운영\n",
            "제2조(효력) 효력이 있다."
        );
        let arts2 = super::articles_from_text(text2).unwrap();
        assert_eq!(arts2.len(), 2);
        let body1 = &arts2[0].text;
        assert!(body1.contains("제2장 및 제3장 외의 규정에 따른 서류"), "{body1}");
        assert!(body1.contains("제2장 규정 적용 대상"), "{body1}");
        assert!(body1.contains("제2장 각 조의 적용"), "{body1}");
        assert!(body1.contains("제2장 규정을 적용한다"), "{body1}");
        assert!(!body1.contains("제2장의2 조직"), "가지번호 장 표제가 제거되어야 함: {body1}");
        assert!(!body1.contains("제1관 보칙"), "관 표제가 제거되어야 함: {body1}");
        assert!(!body1.contains("제2장제1절 운영"), "연속 계층 표제가 제거되어야 함: {body1}");
    }

    #[test]
    fn admrul_plain_text_mok_lines_become_subs() {
        // 합성 최소 사례: 행정규칙 평문(조문내용 한 덩어리)은 목이 <목> 요소 없이
        // 호 본문 줄로만 실린다. 종전에는 subs가 비어 실재 목 인용이 danglingMok이 됐다.
        let xml = "<AdmRulService>\
            <행정규칙기본정보>\
                <행정규칙ID>900201</행정규칙ID>\
                <행정규칙명>시험감독규정</행정규칙명>\
                <행정규칙종류>고시</행정규칙종류>\
                <시행일자>20260101</시행일자>\
            </행정규칙기본정보>\
            <조문내용>제2조(정의) ① 이 규정에서 사용하는 용어는 다음 각 호와 같다.\n\
            3. 대상 기관은 다음 각 목과 같다.\n\
            가. 첫째 기관\n\
            나. 둘째 기관\n\
            다. 삭제 &lt;2024. 1. 1.&gt;\n\
            라. 넷째 기관\n\
            4. 그 밖에 정하는 기관\n\
            제11조(적용) 제2조제1항제3호라목의 기관에 적용한다.</조문내용>\
        </AdmRulService>";
        let law = super::parse_law_bytes("900201.xml", xml.as_bytes(), false, None, false).unwrap();
        let item = &law.articles[0].paras[0].items[0];
        assert_eq!(item.no, super::Int::Small(3000));
        // 양성: 실재하는 라목(4)이 subs에 실려 인용이 해소된다.
        let nos: Vec<super::Int> = item.subs.iter().map(|s| s.no.clone()).collect();
        assert_eq!(
            nos,
            vec![
                super::Int::Small(1),
                super::Int::Small(2),
                super::Int::Small(3),
                super::Int::Small(4)
            ]
        );
        let deleted: Vec<bool> = item.subs.iter().map(|s| s.deleted).collect();
        assert_eq!(deleted, vec![false, false, true, false]);
        // 호 본문은 목 앞 머리만 남고, 목 본문은 subs로 이동한다 (구조화 XML 경로와 동일).
        assert!(item.text.contains("다음 각 목과 같다"), "{}", item.text);
        assert!(!item.text.contains("넷째 기관"), "{}", item.text);
        assert!(item.subs[3].text.contains("넷째 기관"), "{}", item.subs[3].text);
        // 목 없는 다음 호는 종전대로 subs가 비어 있다.
        assert!(law.articles[0].paras[0].items[1].subs.is_empty());

        // 음성 대조: 가·나목만 있는 호에서는 없는 라목(4)이 만들어지지 않는다.
        let arts = super::articles_from_text(
            "제2조(정의) ① 다음 각 호와 같다.\n3. 대상은 다음 각 목과 같다.\n가. 첫째\n나. 둘째",
        )
        .unwrap();
        let item = &arts[0].paras[0].items[0];
        let nos: Vec<super::Int> = item.subs.iter().map(|s| s.no.clone()).collect();
        assert_eq!(nos, vec![super::Int::Small(1), super::Int::Small(2)]);
        assert!(!item.subs.iter().any(|s| s.no == super::Int::Small(4)));
    }

    #[test]
    fn deleted_item_and_sub_flags_preserved_in_skeleton_633() {
        let xml = r#"<법령>
            <기본정보>
                <법령ID>006330</법령ID>
                <법령명_한글>삭제호목법</법령명_한글>
                <법종구분>법률</법종구분>
                <시행일자>20260101</시행일자>
            </기본정보>
            <조문>
                <조문단위>
                    <조문번호>1</조문번호>
                    <조문여부>조문</조문여부>
                    <조문내용>제1조(목록)</조문내용>
                    <항>
                        <항번호>①</항번호>
                        <항내용>① 다음 각 호와 같다.</항내용>
                        <호><호번호>1.</호번호><호내용>1. 삭제 &lt;2025. 1. 1.&gt;</호내용></호>
                        <호>
                            <호번호>2.</호번호>
                            <호내용>2. 유효한 호</호내용>
                            <목><목번호>가.</목번호><목내용>가. 삭제 &lt;2025. 1. 1.&gt;</목내용></목>
                            <목><목번호>나.</목번호><목내용>나. 유효한 목</목내용></목>
                        </호>
                    </항>
                </조문단위>
            </조문>
        </법령>"#;
        let law = super::parse_law_bytes("006330.xml", xml.as_bytes(), true, None, false).unwrap();
        let items = &law.articles[0].paras[0].items;
        assert!(items[0].deleted, "삭제된 호의 deleted 플래그가 skeleton에서도 유지되어야 함");
        assert!(!items[1].deleted);
        assert!(items[1].subs[0].deleted, "삭제된 목의 deleted 플래그가 skeleton에서도 유지되어야 함");
        assert!(!items[1].subs[1].deleted);
    }

    #[test]
    fn deleted_paren_only_forms_at_every_level_47() {
        // #47: 소괄호만 이어지는 삭제 표기는 조·항·호·목 모두 삭제로 표시하고,
        // 뒤에 본문이 이어지면 살아 있는 단위로 유지한다 (INV-02·INV-05·INV-10).
        let xml = r#"<법령>
            <기본정보>
                <법령ID>000047</법령ID>
                <법령명_한글>삭제괄호법</법령명_한글>
                <법종구분>법률</법종구분>
                <시행일자>20260101</시행일자>
            </기본정보>
            <조문>
                <조문단위>
                    <조문번호>1</조문번호>
                    <조문여부>조문</조문여부>
                    <조문내용>제1조 삭제 (2025. 1. 1.)</조문내용>
                </조문단위>
                <조문단위>
                    <조문번호>2</조문번호>
                    <조문여부>조문</조문여부>
                    <조문내용>제2조 삭제(2025. 1. 1.)된 자료는 보관한다.</조문내용>
                </조문단위>
                <조문단위>
                    <조문번호>3</조문번호>
                    <조문여부>조문</조문여부>
                    <조문내용>제3조(목록)</조문내용>
                    <항>
                        <항번호>①</항번호>
                        <항내용>① 삭제 (2025. 1. 1.)</항내용>
                    </항>
                    <항>
                        <항번호>②</항번호>
                        <항내용>② 삭제(개정 2025. 1. 1.)(종전 제1항)</항내용>
                    </항>
                    <항>
                        <항번호>③</항번호>
                        <항내용>③ 삭제(2025. 1. 1.)된 자료의 보관</항내용>
                    </항>
                    <항>
                        <항번호>④</항번호>
                        <항내용>④ 다음 각 호와 같다.</항내용>
                        <호><호번호>1.</호번호><호내용>1. 삭제 (2025. 1. 1.)</호내용></호>
                        <호><호번호>2.</호번호><호내용>2. 삭제(개정 2025. 1. 1.)(종전 제1호)</호내용></호>
                        <호>
                            <호번호>3.</호번호>
                            <호내용>3. 삭제(2025. 1. 1.)된 자료의 보관</호내용>
                            <목><목번호>가.</목번호><목내용>가. 삭제 (2025. 1. 1.)</목내용></목>
                            <목><목번호>나.</목번호><목내용>나. 삭제(2025. 1. 1.)된 자료의 보관</목내용></목>
                        </호>
                    </항>
                </조문단위>
            </조문>
        </법령>"#;
        let law = super::parse_law_bytes("000047.xml", xml.as_bytes(), true, None, false).unwrap();
        assert!(law.articles[0].deleted, "소괄호 삭제 조");
        assert!(!law.articles[1].deleted, "본문이 이어지는 조는 살아 있어야 함");
        let paras = &law.articles[2].paras;
        assert!(paras[0].deleted, "소괄호 삭제 항");
        assert!(paras[1].deleted, "개정·종전 소괄호만 이어지는 항");
        assert!(!paras[2].deleted, "본문이 이어지는 항은 살아 있어야 함");
        let items = &paras[3].items;
        assert!(items[0].deleted, "소괄호 삭제 호");
        assert!(items[1].deleted, "개정·종전 소괄호만 이어지는 호");
        assert!(!items[2].deleted, "본문이 이어지는 호는 살아 있어야 함");
        assert!(items[2].subs[0].deleted, "소괄호 삭제 목");
        assert!(!items[2].subs[1].deleted, "본문이 이어지는 목은 살아 있어야 함");
    }

    #[test]
    fn deleted_judgment_matches_klaw_check_47() {
        // klaw-check deleted_rx 와 같은 입력에서 같은 판정을 내야 한다 (#47).
        // 〈…〉·전각 괄호는 klaw-xml 만 받는 상위집합이라 대조에서 제외한다.
        let check = regex::Regex::new(
            r"^\s*(?:제\d+조(?:의\d+)?\s*)?삭제\s*(?:<[^>]*>|\[[^\]]*\]|\([^)]*\)|\s)*\z",
        )
        .unwrap();
        for case in [
            "삭제",
            "삭제 <2025. 1. 1.>",
            "삭제 (2025. 1. 1.)",
            "삭제(개정 2025. 1. 1.)(종전 제2호)",
            "삭제 [2025. 1. 1.]",
            "제3조 삭제 (2025. 1. 1.)",
            "삭제(2025. 1. 1.)된 자료의 보관",
            "삭제된 자료의 보관",
            "삭제 (2025. 1. 1.) 자료",
            "유효한 본문",
            // 혼합 순서: 소괄호 뒤 꺾쇠·대괄호 그룹이 이어져도 삭제다 (적대 리뷰 차단).
            "삭제 (2025) <2026>",
            "삭제 (2025) [2026]",
            "삭제 [2025] (2026)",
            "삭제 <2025> (2026)",
            // 그룹 사이 공백 허용, 이중 괄호·본문 끼임·시작 앵커 음성 케이스 (INV-10).
            "삭제 (2025) (종전)",
            "삭제 ((2025))",
            "삭제 (2025) 자료 (종전)",
            "유효 삭제 (2025)",
        ] {
            assert_eq!(super::deleted(case), check.is_match(case), "판정 불일치: {case}");
        }
        // 전각 괄호·〈…〉는 klaw-xml 상위집합이라 직접 고정한다.
        assert!(super::deleted("삭제 （2025）"), "전각 괄호 삭제");
        assert!(super::deleted("삭제 (2025) 〈2026〉"), "소괄호 뒤 〈…〉 그룹");
    }

    #[test]
    fn boundary_part_annex_overflow_and_empty_root_are_rejected_or_marked_unsure() {
        let xml = r#"<법령>
            <기본정보>
                <법령ID>001234</법령ID>
                <법령명_한글>경계시험법</법령명_한글>
                <법종구분>법률</법종구분>
                <시행일자>20250101</시행일자>
                <공포일자>20250101</공포일자>
                <공포번호>1</공포번호>
            </기본정보>
            <부칙>
                <부칙단위>
                    <부칙공포일자>20250101</부칙공포일자>
                    <부칙공포번호>1</부칙공포번호>
                    <부칙내용>부칙 &lt;제1호, 2025.1.1.&gt; 이 법은 공포한 날부터 시행한다. 이 법은 시행일부터 9999999999999999999999년간 효력을 가진다.</부칙내용>
                </부칙단위>
            </부칙>
        </법령>"#;

        // 1) --part 범위 밖 입력 거부
        assert!(super::parse_law_bytes("001234.xml", xml.as_bytes(), false, Some((2, 2)), false).is_err());
        assert!(super::parse_law_bytes("001234.xml", xml.as_bytes(), false, Some((-1, -2)), false).is_err());
        assert!(super::parse_law_bytes("001234.xml", xml.as_bytes(), false, Some((0, 0)), false).is_err());

        // 2) 유효기간 숫자 오버플로가 0으로 바뀌어 valid에 들어가면 안 됨
        let parsed = super::parse_law_bytes("001234.xml", xml.as_bytes(), false, None, false).unwrap();
        assert!(parsed.eff_clause.as_ref().and_then(|e| e.valid.as_ref()).is_none());

        // 3) 자치법규 별표 큰 번호가 잘린 코드가 되지 않고 annex_unsure=true로 표시됨
        assert!(super::parse_annex_title("별표 12345").is_empty());
        assert!(super::parse_annex_title("별표 1의1234").is_empty());
        assert!(super::parse_annex_title("별표 1, 3000").is_empty());
        let ord_xml = r#"<법령>
            <자치법규기본정보>
                <자치법규ID>900001</자치법규ID>
                <자치법규명>시험조례</자치법규명>
                <시행일자>20250101</시행일자>
            </자치법규기본정보>
            <별표>
                <별표단위>
                    <별표구분>별표</별표구분>
                    <별표번호>1</별표번호>
                    <별표제목>별표 12345 기준</별표제목>
                </별표단위>
            </별표>
        </법령>"#;
        let ord = super::parse_law_bytes("900001.xml", ord_xml.as_bytes(), false, None, false).unwrap();
        assert!(ord.annex_unsure, "범위 초과 별표 번호는 annex_unsure=true 이어야 함");
        assert!(!ord.annexes.iter().any(|a| a.code == super::Int::Small(1234000)));

        // 4) 빈 루트 XML은 유령 법령을 만들지 않고 오류 반환
        assert!(super::parse_law_bytes("ghost.xml", b"<root/>", false, None, false).is_err());
        assert!(super::parse_law_bytes("ghost.xml", "<법령/>".as_bytes(), false, None, false).is_err());

        // 5) 연도 0 시행일자는 유효 날짜로 채택하지 않음 (#771)
        let y0_xml = r#"<법령>
            <기본정보>
                <법령ID>001235</법령ID>
                <법령명_한글>연도영시험법</법령명_한글>
                <법종구분>법률</법종구분>
                <시행일자>20250101</시행일자>
                <공포일자>20250101</공포일자>
                <공포번호>1</공포번호>
            </기본정보>
            <부칙>
                <부칙단위>
                    <부칙공포일자>20250101</부칙공포일자>
                    <부칙공포번호>1</부칙공포번호>
                    <부칙내용>부칙 &lt;제1호, 2025.1.1.&gt; 이 법은 0000년 2월 29일부터 시행한다.</부칙내용>
                </부칙단위>
            </부칙>
        </법령>"#;
        let y0 = super::parse_law_bytes("001235.xml", y0_xml.as_bytes(), false, None, false).unwrap();
        assert!(y0.eff_clause.is_none());
    }

    #[test]
    fn prom_date_is_emitted_independently_of_eff_clause_843() {
        let xml = r#"<법령>
            <기본정보>
                <법령ID>000843</법령ID>
                <법령명_한글>공포일시험법</법령명_한글>
                <법종구분>법률</법종구분>
                <시행일자>99991231</시행일자>
                <공포일자>20240101</공포일자>
            </기본정보>
        </법령>"#;
        let law = super::parse_law_bytes("000843.xml", xml.as_bytes(), false, None, false).unwrap();
        assert!(law.eff_clause.is_none(), "시행일 9999 자리표시면 eff_clause 가 없다");
        assert_eq!(law.prom_date, "20240101", "eff_clause 와 무관하게 공포일을 내보낸다");
        let mut out = String::new();
        super::write_law(&mut out, &law);
        assert!(out.contains("\"prom_date\": \"20240101\""), "{out}");

        // 문맥 전용 파싱도 기본정보의 공포일은 그대로 싣는다.
        let ctx = super::parse_law_bytes("000843.xml", xml.as_bytes(), true, None, false).unwrap();
        assert!(ctx.eff_clause.is_none());
        assert_eq!(ctx.prom_date, "20240101");

        // 달력에 없는 날짜는 공포일로 채택하지 않는다.
        let bad = xml.replace("20240101", "20240230");
        let law_bad = super::parse_law_bytes("000843b.xml", bad.as_bytes(), false, None, false).unwrap();
        assert_eq!(law_bad.prom_date, "");
    }

    #[test]
    fn add_signals_validate_date_and_dedupe_addenda_843() {
        let xml = r#"<법령>
            <기본정보>
                <법령ID>000844</법령ID>
                <법령명_한글>부칙신호시험법</법령명_한글>
                <법종구분>법률</법종구분>
                <시행일자>20260101</시행일자>
            </기본정보>
            <부칙>
                <부칙단위>
                    <부칙공포일자>20240101</부칙공포일자>
                    <부칙내용>부칙 시험한다. 및 및 시험한다.</부칙내용>
                </부칙단위>
                <부칙단위>
                    <부칙공포일자>20240101</부칙공포일자>
                    <부칙내용>부칙 시험한다. 및 및 시험한다.</부칙내용>
                </부칙단위>
                <부칙단위>
                    <부칙내용>부칙 시험한다. 그 그 시험한다.</부칙내용>
                </부칙단위>
                <부칙단위>
                    <부칙공포일자>20240230</부칙공포일자>
                    <부칙내용>부칙 시험한다. 이 이 시험한다.</부칙내용>
                </부칙단위>
            </부칙>
        </법령>"#;
        let law = super::parse_law_bytes("000844.xml", xml.as_bytes(), false, None, false).unwrap();
        let sigs = law.add_signals.as_ref().unwrap();
        // 중복 부칙은 한 번만 실리고, 없는 날짜·달력 밖 날짜는 날짜 모름(None)으로 남는다.
        assert_eq!(sigs.len(), 3, "{:?}", sigs.iter().map(|(d, g)| (d, g.kind)).collect::<Vec<_>>());
        assert!(sigs.iter().all(|(_, g)| g.kind == "repeatedWord"));
        assert_eq!(sigs[0].0.as_deref(), Some("20240101"));
        assert_eq!(sigs[1].0, None);
        assert_eq!(sigs[2].0, None);
        let mut out = String::new();
        super::write_law(&mut out, &law);
        assert!(out.contains("[\"20240101\", \"repeatedWord\""), "{out}");
        assert!(out.contains("[null, \"repeatedWord\""), "{out}");
    }

    #[test]
    fn amendment_keeps_all_texts_and_child_tails_843() {
        let xml = r#"<법령>
            <기본정보>
                <법령ID>000845</법령ID>
                <법령명_한글>개정문시험법</법령명_한글>
                <법종구분>법률</법종구분>
                <시행일자>20260101</시행일자>
            </기본정보>
            <개정문>
                <개정문내용>제1조 중 "10"을 "20"으로 한다.</개정문내용>
                <개정문내용>제2조 중 "<b>가</b>"를 "<i>나</i>"로 한다.</개정문내용>
            </개정문>
        </법령>"#;
        let law = super::parse_law_bytes("000845.xml", xml.as_bytes(), false, None, false).unwrap();
        assert_eq!(
            law.amendment,
            "제1조 중 \"10\"을 \"20\"으로 한다.\n제2조 중 \"가\"를 \"나\"로 한다."
        );
    }
}
