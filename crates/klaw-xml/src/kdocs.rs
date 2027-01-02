//! 법령이 아닌 원문(헌재결정례·판례·법령해석례·행정심판례·조약·별표·서식)을
//! `klaw-xml`의 `Law` 레코드 꼴로 바꾼다 (#258, #419).
//!
//! `ksem/kdocs.py`의 결정적 규칙을 Rust로 이식한 것으로, 판정은 하지 않고
//! 유형마다 읽는 칸과 원문 구조만 변환한다.

use crate::{
    annex_number_is_zero, annex_number_valid, artnum, parse_annex_title, strip, Annex, Art, Int,
    Item, Law, Para, Sub,
};
use regex::Regex;
use roxmltree::{Document, Node};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocCategory {
    Case,
    Treaty,
    Annex,
    Statute,
    EnglishLaw,
    Relation,
    Term,
    Catalog,
}

pub const CASE: &[&str] = &["detc", "prec", "expc", "decc"];
pub const KINDS: &[&str] = &[
    // 기존 6종
    "detc", "prec", "expc", "decc", "trty", "licbyl",
    // 부처별 법령해석 39종
    "dapaCgmExpc", "kcgCgmExpc", "kcsCgmExpc", "kdcaCgmExpc", "kfsCgmExpc", "khsCgmExpc",
    "kipoCgmExpc", "kmaCgmExpc", "kostatCgmExpc", "mafraCgmExpc", "mcstCgmExpc", "meCgmExpc",
    "mfdsCgmExpc", "mmaCgmExpc", "mndCgmExpc", "moeCgmExpc", "moefCgmExpc", "moelCgmExpc",
    "mofCgmExpc", "mofaCgmExpc", "mogefCgmExpc", "mohwCgmExpc", "moisCgmExpc", "mojCgmExpc",
    "molegCgmExpc", "molitCgmExpc", "motieCgmExpc", "mouCgmExpc", "mpmCgmExpc", "mpvaCgmExpc",
    "msitCgmExpc", "mssCgmExpc", "naaccCgmExpc", "nfaCgmExpc", "npaCgmExpc", "ntsCgmExpc",
    "okaCgmExpc", "ppsCgmExpc", "rdaCgmExpc",
    // 위원회 결정문·감사원 사전컨설팅 13종
    "acr", "baiPvcs", "ecc", "eiac", "fsc", "ftc", "iaciac", "kcc", "nhrck", "nlrc", "oclt", "ppc", "sfc",
    // 특별행정심판례 4종
    "acrSpecialDecc", "adapSpecialDecc", "kmstSpecialDecc", "ttSpecialDecc",
    // 학칙·공단·공공기관 3종
    "school", "public", "pi",
    // 별표·서식 2종
    "admbyl", "ordinbyl",
    // 시행일 법령 3종
    "eflaw_current", "eflaw_upcoming", "eflaw_history",
    // 영문법령 1종
    "elaw",
    // 신구법·삼단비교·위임·체계도·관련법령 7종
    "oldAndNew", "admrulOldAndNew", "thdCmp_cite", "thdCmp_deleg", "lsDelegated", "lsRlt", "lsStmd",
    // 법령용어·일상용어 본문 4종
    "lstrm", "lstrmRlt", "lstrmRltJo", "dlytrmRlt",
    // 목록 전용 카탈로그 8종
    "delHst", "drlaw", "lnkLs", "lnkOrd", "lsAbrv", "oneview", "lstrmAI", "dlytrm",
];
pub const CASE_LEVEL: i64 = 9;
pub const SEC: i64 = 100_000_000;

pub fn is_valid_doc(kind: &str) -> bool {
    KINDS.contains(&kind)
}

pub fn is_case_doc(kind: &str) -> bool {
    is_case_kind(kind)
}

pub fn category_of(kind: &str) -> Option<DocCategory> {
    match kind {
        "detc" | "prec" | "expc" | "decc" => Some(DocCategory::Case),
        k if k.ends_with("CgmExpc") && is_valid_doc(k) => Some(DocCategory::Case),
        "acr" | "baiPvcs" | "ecc" | "eiac" | "fsc" | "ftc" | "iaciac" | "kcc" | "nhrck"
        | "nlrc" | "oclt" | "ppc" | "sfc" => Some(DocCategory::Case),
        "acrSpecialDecc" | "adapSpecialDecc" | "kmstSpecialDecc" | "ttSpecialDecc" => {
            Some(DocCategory::Case)
        }
        "trty" => Some(DocCategory::Treaty),
        "licbyl" | "admbyl" | "ordinbyl" => Some(DocCategory::Annex),
        "school" | "public" | "pi" | "eflaw_current" | "eflaw_upcoming" | "eflaw_history" => {
            Some(DocCategory::Statute)
        }
        "elaw" => Some(DocCategory::EnglishLaw),
        "oldAndNew" | "admrulOldAndNew" | "thdCmp_cite" | "thdCmp_deleg" | "lsDelegated"
        | "lsRlt" | "lsStmd" => Some(DocCategory::Relation),
        "lstrm" | "lstrmRlt" | "lstrmRltJo" | "dlytrmRlt" => Some(DocCategory::Term),
        "delHst" | "drlaw" | "lnkLs" | "lnkOrd" | "lsAbrv" | "oneview" | "lstrmAI" | "dlytrm" => {
            Some(DocCategory::Catalog)
        }
        _ => None,
    }
}

pub fn is_case_kind(kind: &str) -> bool {
    matches!(category_of(kind), Some(DocCategory::Case))
}

pub fn is_annex_kind(kind: &str) -> bool {
    matches!(category_of(kind), Some(DocCategory::Annex))
}

pub fn is_aux_kind(kind: &str) -> bool {
    matches!(
        category_of(kind),
        Some(
            DocCategory::EnglishLaw
                | DocCategory::Relation
                | DocCategory::Term
                | DocCategory::Catalog
        )
    )
}

pub fn is_bulk_kind(kind: &str) -> bool {
    matches!(
        kind,
        "eflaw_history" | "lstrmAI" | "dlytrm" | "lstrmRlt" | "lstrmRltJo" | "dlytrmRlt"
    )
}

pub fn default_no_sem(kind: &str) -> bool {
    is_aux_kind(kind) || kind == "eflaw_history"
}

pub fn default_no_lean(_kind: &str) -> bool {
    false
}

pub fn needs_law_context(kind: &str) -> bool {
    !matches!(
        kind,
        "elaw" | "delHst" | "lstrmAI" | "lstrmRlt" | "dlytrm" | "dlytrmRlt"
    )
}

pub fn kind_name(kind: &str) -> &'static str {
    match kind {
        "detc" => "헌재결정례",
        "prec" => "판례",
        "expc" => "법령해석례",
        "decc" => "행정심판례",
        "trty" => "조약",
        "licbyl" => "별표·서식",
        "dapaCgmExpc" => "방위사업청 법령해석",
        "kcgCgmExpc" => "해양경찰청 법령해석",
        "kcsCgmExpc" => "관세청 법령해석",
        "kdcaCgmExpc" => "질병관리청 법령해석",
        "kfsCgmExpc" => "산림청 법령해석",
        "khsCgmExpc" => "국가유산청 법령해석",
        "kipoCgmExpc" => "지식재산처 법령해석",
        "kmaCgmExpc" => "기상청 법령해석",
        "kostatCgmExpc" => "국가데이터처 법령해석",
        "mafraCgmExpc" => "농림축산식품부 법령해석",
        "mcstCgmExpc" => "문화체육관광부 법령해석",
        "meCgmExpc" => "기후에너지환경부 법령해석",
        "mfdsCgmExpc" => "식품의약품안전처 법령해석",
        "mmaCgmExpc" => "병무청 법령해석",
        "mndCgmExpc" => "국방부 법령해석",
        "moeCgmExpc" => "교육부 법령해석",
        "moefCgmExpc" => "재정경제부 법령해석",
        "moelCgmExpc" => "고용노동부 법령해석",
        "mofCgmExpc" => "해양수산부 법령해석",
        "mofaCgmExpc" => "외교부 법령해석",
        "mogefCgmExpc" => "성평등가족부 법령해석",
        "mohwCgmExpc" => "보건복지부 법령해석",
        "moisCgmExpc" => "행정안전부 법령해석",
        "mojCgmExpc" => "법무부 법령해석",
        "molegCgmExpc" => "법제처 법령해석",
        "molitCgmExpc" => "국토교통부 법령해석",
        "motieCgmExpc" => "산업통상부 법령해석",
        "mouCgmExpc" => "통일부 법령해석",
        "mpmCgmExpc" => "인사혁신처 법령해석",
        "mpvaCgmExpc" => "국가보훈부 법령해석",
        "msitCgmExpc" => "과학기술정보통신부 법령해석",
        "mssCgmExpc" => "중소벤처기업부 법령해석",
        "naaccCgmExpc" => "행정중심복합도시건설청 법령해석",
        "nfaCgmExpc" => "소방청 법령해석",
        "npaCgmExpc" => "경찰청 법령해석",
        "ntsCgmExpc" => "국세청 법령해석",
        "okaCgmExpc" => "재외동포청 법령해석",
        "ppsCgmExpc" => "조달청 법령해석",
        "rdaCgmExpc" => "농촌진흥청 법령해석",
        "acr" => "국민권익위원회 결정문",
        "baiPvcs" => "감사원 사전컨설팅의견서",
        "ecc" => "중앙환경분쟁조정위원회 결정문",
        "eiac" => "고용보험심사위원회 결정문",
        "fsc" => "금융위원회 결정문",
        "ftc" => "공정거래위원회 의결서",
        "iaciac" => "산업재해보상보험재심사위원회 재결례",
        "kcc" => "방송미디어통신위원회 의결서",
        "nhrck" => "국가인권위원회 결정문",
        "nlrc" => "노동위원회 판정례",
        "oclt" => "중앙토지수용위원회 재결례",
        "ppc" => "개인정보보호위원회 의결서",
        "sfc" => "증권선물위원회 의결서",
        "acrSpecialDecc" => "국민권익위원회 특별행정심판례",
        "adapSpecialDecc" => "인사혁신처 소청심사 특별행정심판례",
        "kmstSpecialDecc" => "해양안전심판원 특별행정심판례",
        "ttSpecialDecc" => "조세심판원 특별행정심판례",
        "school" => "학교규정",
        "public" => "공단·공공기관 규정",
        "pi" => "공공기관 규정(pi)",
        "admbyl" => "행정규칙 별표·서식",
        "ordinbyl" => "자치법규 별표·서식",
        "eflaw_current" => "시행일 법령(현행)",
        "eflaw_upcoming" => "시행일 법령(시행예정)",
        "eflaw_history" => "시행일 법령(연혁)",
        "elaw" => "영문법령",
        "oldAndNew" => "신구법 비교",
        "admrulOldAndNew" => "행정규칙 신구법 비교",
        "thdCmp_cite" => "인용조문 삼단비교",
        "thdCmp_deleg" => "위임조문 삼단비교",
        "lsDelegated" => "위임법령",
        "lsRlt" => "관련법령",
        "lsStmd" => "법령체계도",
        "lstrm" => "법령용어",
        "lstrmRlt" => "법령용어 연계",
        "lstrmRltJo" => "법령용어 조문연계",
        "dlytrmRlt" => "일상용어 연계",
        "delHst" => "삭제이력 목록",
        "drlaw" => "조례위임 조문 목록",
        "lnkLs" => "연계법령 목록",
        "lnkOrd" => "연계자치법규 목록",
        "lsAbrv" => "법령약칭 목록",
        "oneview" => "한눈보기 목록",
        "lstrmAI" => "법령용어(AI) 목록",
        "dlytrm" => "일상용어 목록",
        _ => "",
    }
}

fn sec_code(name: &str) -> i64 {
    match name {
        "주문" => 1,
        "판결요지" => 2,
        "결정요지" => 3,
        "재결요지" => 4,
        "회답" => 5,
        "별표" => 6,
        "서식" => 7,
        "부록" => 8,
        "구조문" => 9,
        "신조문" => 10,
        "삼단비교" => 11,
        "위임정보" => 12,
        "관련법령" => 13,
        "체계도" => 14,
        "용어정의" => 15,
        "용어연계" => 16,
        "목록" => 17,
        "판시사항" => 18,
        "이유" => 19,
        "전문" => 20,
        _ => 8,
    }
}

pub(crate) fn try_sec_name_of(code_idx: i64) -> Option<&'static str> {
    match code_idx {
        1 => Some("주문"),
        2 => Some("판결요지"),
        3 => Some("결정요지"),
        4 => Some("재결요지"),
        5 => Some("회답"),
        6 => Some("별표"),
        7 => Some("서식"),
        8 => Some("부록"),
        9 => Some("구조문"),
        10 => Some("신조문"),
        11 => Some("삼단비교"),
        12 => Some("위임정보"),
        13 => Some("관련법령"),
        14 => Some("체계도"),
        15 => Some("용어정의"),
        16 => Some("용어연계"),
        17 => Some("목록"),
        18 => Some("판시사항"),
        19 => Some("이유"),
        20 => Some("전문"),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) fn sec_name_of(code_idx: i64) -> &'static str {
    try_sec_name_of(code_idx).unwrap_or("부록")
}

fn sec_is_no_sem(sec_name: &str) -> bool {
    matches!(sec_name, "이유" | "전문")
}

struct CaseSpec {
    id_tags: &'static [&'static str],
    no_tags: &'static [&'static str],
    date_tags: &'static [&'static str],
    org_tag: Option<&'static str>,
    secs: &'static [(&'static [&'static str], &'static str)],
    whole: Option<&'static str>,
    skip: &'static [&'static str],
    extra: &'static [&'static str],
    decc_clean: bool,
}

fn case_spec(kind: &str) -> Option<CaseSpec> {
    if kind.ends_with("CgmExpc") && is_valid_doc(kind) {
        return Some(CaseSpec {
            id_tags: &["법령해석일련번호", "법령해석례일련번호"],
            no_tags: &["안건번호"],
            date_tags: &["해석일자", "회신일자"],
            org_tag: Some("해석기관명"),
            secs: &[(&["회답"], "회답"), (&["이유"], "이유")],
            whole: None,
            skip: &["질의요지"],
            extra: &["안건명", "질의요지", "관련법령"],
            decc_clean: false,
        });
    }
    if matches!(
        kind,
        "acrSpecialDecc" | "adapSpecialDecc" | "kmstSpecialDecc" | "ttSpecialDecc"
    ) {
        return Some(CaseSpec {
            id_tags: &["특별행정심판재결례일련번호"],
            no_tags: &["사건번호", "재결번호", "청구번호"],
            date_tags: &["의결일자"],
            org_tag: Some("재결청"),
            secs: &[
                (&["재결요지"], "재결요지"),
                (&["주문"], "주문"),
                (&["이유"], "이유"),
            ],
            whole: None,
            skip: &["청구취지", "처분요지", "소청이유"],
            extra: &["사건명", "관련법령", "관계법령"],
            decc_clean: true,
        });
    }
    match kind {
        "detc" => Some(CaseSpec {
            id_tags: &["헌재결정례일련번호"],
            no_tags: &["사건번호"],
            date_tags: &["종국일자"],
            org_tag: None,
            secs: &[(&["판시사항"], "판시사항"), (&["결정요지"], "결정요지")],
            whole: Some("전문"),
            skip: &["심판대상조문"],
            extra: &["참조조문", "심판대상조문"],
            decc_clean: false,
        }),
        "prec" => Some(CaseSpec {
            id_tags: &["판례정보일련번호", "판례일련번호"],
            no_tags: &["사건번호"],
            date_tags: &["선고일자"],
            org_tag: None,
            secs: &[(&["판시사항"], "판시사항"), (&["판결요지"], "판결요지")],
            whole: Some("판례내용"),
            skip: &[],
            extra: &["참조조문"],
            decc_clean: false,
        }),
        "expc" => Some(CaseSpec {
            id_tags: &["법령해석례일련번호"],
            no_tags: &["안건번호"],
            date_tags: &["해석일자"],
            org_tag: None,
            secs: &[(&["회답"], "회답"), (&["이유"], "이유")],
            whole: None,
            skip: &["질의요지"],
            extra: &["안건명", "질의요지"],
            decc_clean: false,
        }),
        "decc" => Some(CaseSpec {
            id_tags: &["행정심판례일련번호", "행정심판재결례일련번호"],
            no_tags: &["사건번호"],
            date_tags: &["의결일자"],
            org_tag: None,
            secs: &[
                (&["재결요지"], "재결요지"),
                (&["주문"], "주문"),
                (&["이유"], "이유"),
            ],
            whole: None,
            skip: &["청구취지"],
            extra: &[],
            decc_clean: true,
        }),
        "acr" => Some(CaseSpec {
            id_tags: &["결정문일련번호"],
            no_tags: &["의안번호"],
            date_tags: &["의결일", "의결일자"],
            org_tag: Some("기관명"),
            secs: &[
                (&["결정요지"], "결정요지"),
                (&["주문"], "주문"),
                (&["이유"], "이유"),
            ],
            whole: None,
            skip: &["별지"],
            extra: &["제목", "민원표시"],
            decc_clean: false,
        }),
        "ppc" => Some(CaseSpec {
            id_tags: &["결정문일련번호"],
            no_tags: &["안건번호"],
            date_tags: &["의결일자", "의결연월일"],
            org_tag: Some("기관명"),
            secs: &[
                (&["결정요지"], "결정요지"),
                (&["주문"], "주문"),
                (&["이유"], "이유"),
            ],
            whole: None,
            skip: &["배경", "별지"],
            extra: &["안건명"],
            decc_clean: false,
        }),
        "baiPvcs" => Some(CaseSpec {
            id_tags: &["감사원사전컨설팅의견서일련번호"],
            no_tags: &["접수번호"],
            date_tags: &["회답일자"],
            org_tag: Some("신청기관명"),
            secs: &[(&["종합의견", "검토결과", "요지"], "회답")],
            whole: None,
            skip: &["개요", "판단기준"],
            extra: &["의견서명", "요지"],
            decc_clean: false,
        }),
        "ecc" => Some(CaseSpec {
            id_tags: &["결정문일련번호"],
            no_tags: &["의결번호"],
            date_tags: &["의결일자"],
            org_tag: None,
            secs: &[(&["주문"], "주문"), (&["이유"], "이유")],
            whole: None,
            skip: &["당사자주장", "사실조사결과", "평가의견", "분쟁의경과"],
            extra: &["사건명", "사건의개요"],
            decc_clean: false,
        }),
        "eiac" => Some(CaseSpec {
            id_tags: &["결정문일련번호"],
            no_tags: &["사건번호"],
            date_tags: &["의결일자"],
            org_tag: Some("기관명"),
            secs: &[
                (&["개요"], "재결요지"),
                (&["주문"], "주문"),
                (&["이유"], "이유"),
            ],
            whole: None,
            skip: &["청구취지"],
            extra: &["사건명", "사건의분류"],
            decc_clean: true,
        }),
        "fsc" => Some(CaseSpec {
            id_tags: &["결정문일련번호"],
            no_tags: &["의결번호"],
            date_tags: &["의결일자"],
            org_tag: Some("기관명"),
            secs: &[(&["조치내용"], "주문")],
            whole: None,
            skip: &["조치이유", "조치대상자의인적사항"],
            extra: &["안건명"],
            decc_clean: false,
        }),
        "ftc" => Some(CaseSpec {
            id_tags: &["결정문일련번호"],
            no_tags: &["사건번호", "결정번호"],
            date_tags: &["의결일자", "결정일자"],
            org_tag: None,
            secs: &[(&["주문", "시정권고사항"], "주문"), (&["이유"], "이유")],
            whole: None,
            skip: &["신청취지", "시정권고이유", "의결문", "결정요지"],
            extra: &["사건명", "시정권고참조법률", "법위반내용"],
            decc_clean: false,
        }),
        "iaciac" => Some(CaseSpec {
            id_tags: &["결정문일련번호"],
            no_tags: &["사건번호"],
            date_tags: &["의결일자"],
            org_tag: None,
            secs: &[
                (&["쟁점"], "재결요지"),
                (&["주문"], "주문"),
                (&["이유"], "이유"),
            ],
            whole: None,
            skip: &["청구취지"],
            extra: &["사건", "사건대분류"],
            decc_clean: true,
        }),
        "kcc" => Some(CaseSpec {
            id_tags: &["결정문일련번호"],
            no_tags: &["사건번호", "안건번호"],
            date_tags: &["의결일자"],
            org_tag: Some("기관명"),
            secs: &[(&["주문"], "주문"), (&["이유"], "이유")],
            whole: None,
            skip: &[],
            extra: &["안건명"],
            decc_clean: false,
        }),
        "nhrck" => Some(CaseSpec {
            id_tags: &["결정문일련번호"],
            no_tags: &["사건번호"],
            date_tags: &["의결일자"],
            org_tag: Some("위원회명"),
            secs: &[
                (&["판단요지", "결정요지"], "결정요지"),
                (&["주문", "주문요지"], "주문"),
                (&["이유"], "이유"),
            ],
            whole: None,
            skip: &["결정례전문", "별지"],
            extra: &["사건명"],
            decc_clean: false,
        }),
        "nlrc" => Some(CaseSpec {
            id_tags: &["결정문일련번호"],
            no_tags: &["사건번호"],
            date_tags: &["등록일"],
            org_tag: Some("기관명"),
            secs: &[(&["판정요지", "판정사항", "내용"], "결정요지")],
            whole: None,
            skip: &["판정결과"],
            extra: &["제목", "판정사항"],
            decc_clean: false,
        }),
        "oclt" => Some(CaseSpec {
            id_tags: &["결정문일련번호"],
            no_tags: &[],
            date_tags: &[],
            org_tag: None,
            secs: &[(&["판단"], "결정요지")],
            whole: None,
            skip: &["주해"],
            extra: &["제목", "관련규정", "관련법리", "근거"],
            decc_clean: false,
        }),
        "sfc" => Some(CaseSpec {
            id_tags: &["결정문일련번호"],
            no_tags: &["의결번호"],
            date_tags: &["의결일자"],
            org_tag: Some("기관명"),
            secs: &[(&["조치내용"], "주문")],
            whole: None,
            skip: &["조치이유", "조치대상자의인적사항"],
            extra: &["안건명"],
            decc_clean: false,
        }),
        _ => None,
    }
}

struct Rx {
    br: Regex,
    hidden_span: Regex,
    tag: Regex,
    date_sep: Regex,
    jumun_start: Regex,
    jumun_end: Regex,
    head: Regex,
    old_ver: Regex,
    polite: Regex,
    su_neun: Regex,
    quoted_law: Regex,
    bare_law: Regex,
    table: Regex,
    block: Regex,
    sent: Regex,
    sent_end: Regex,
    word: Regex,
    word_end: Regex,
    word_start: Regex,
    mark: Regex,
    split_branch: Regex,
    trty_art: Regex,
    trty_para: Regex,
    trty_item: Regex,
    trty_sub: Regex,
    fam_tail: Regex,
    fam_space: Regex,
    decc_head_start: Regex,
    decc_result: Regex,
    decc_upper_org: Regex,
    decc_date_end: Regex,
    case_party_head: Regex,
    detc_party_tail: Regex,
    case_addr_line: Regex,
}

fn rx() -> &'static Rx {
    static RX: OnceLock<Rx> = OnceLock::new();
    RX.get_or_init(|| Rx {
        br: Regex::new(r"(?i)<br\s*/?>|</p>").unwrap(),
        hidden_span: Regex::new(r#"(?is)<span\b[^>]*display\s*:\s*none[^>]*>.*?</span>"#).unwrap(),
        tag: Regex::new(r"</?[A-Za-z][^>]*>").unwrap(),
        date_sep: Regex::new(
            r"(?:^|\D)(\d{4})\s*(?:[.\-/]\s*(\d{1,2})\s*[.\-/]\s*(\d{1,2})|년\s*(\d{1,2})\s*월\s*(\d{1,2})\s*일)(?:\D|$)",
        )
        .unwrap(),
        jumun_start: Regex::new(r"(?m)(?:[【\[]\s*주\s*문\s*[】\]]|^[ \t]*주\s{2,}문[ \t]*$|^[ \t]*주\s*문\s*[:：])").unwrap(),
        jumun_end: Regex::new(r"(?m)(?:[【\[]\s*이\s*유\s*[】\]]|^[ \t]*이\s{2,}유[ \t]*$|^[ \t]*이\s*유\s*[:：])").unwrap(),
        head: Regex::new(r"(?m)^[ \t]*(?:\[\d{1,2}\]|(?:[가-하]|\d{1,2})\.(?:[ \t]+|$))[ \t]*").unwrap(),
        old_ver: Regex::new(concat!(
            r"(?:^|[^가-힣])(?:",
            r"구[ \t]*(?:\(舊\)[ \t]*)?[「｢][ \t]*[가-힣]",
            r"|구[ \t]*\(舊\)[ \t]*[가-힣]",
            r"|\(구\)[ \t]*[「｢]?[ \t]*[가-힣]",
            r"|구[ \t]+[가-힣0-9ㆍ·]{1,25}(?:기본법|특별법|특별조치법|시행령|시행규칙|법률|법|조례|규칙|규정|헌법)(?:[ \t]*(?:시행령|시행규칙))?(?:[ \t]*(?:제[ \t]*\d+[ \t]*조|\()|[의에을를은는이가와과,.]|$)",
            r"|구[ \t]+[가-힣0-9ㆍ· \t]{1,40}?(?:기본법|특별법|특별조치법|시행령|시행규칙|법률|법|조례|규칙|규정|헌법)[ \t]*(?:제[ \t]*\d+[ \t]*조|\()",
            r"|구[ \t]*(?:시행령|시행규칙|법률|법|조례|규칙|규정|헌법)(?:[ \t]*제[ \t]*\d+[ \t]*조|[의에을를은는이가와과,.()\s]|$)",
            r")|(?:개정|폐지|제정)(?:되기\s*(?:이\s*)?전|\s*전(?:의|\s))|전의\s*것|종전의?\s",
        ))
        .unwrap(),
        polite: Regex::new(r"([가-힣])니다([^가-힣]|$)").unwrap(),
        su_neun: Regex::new(r"수는 (없다|있다)").unwrap(),
        quoted_law: Regex::new(r"[「｢]([^」｣]{2,80})[」｣]").unwrap(),
        bare_law: Regex::new(r"([가-힣][가-힣0-9ㆍ·\s]{1,40}?(?:기본법|특별법|특별조치법|시행령|시행규칙|법률|법|규칙|규정|조례|헌법))(?:\s+제\s*\d+\s*조)").unwrap(),
        table: Regex::new(r"[─-╿]").unwrap(),
        block: Regex::new(r"^\s*(?:\d{1,2}\.(?:[^0-9]|$)|[가-하]\.|\d{1,2}\)|[가-하]\)|\(\d{1,2}\)|\([가-하]\)|[①-⑳※■◦○●□·∙\-*<\[]|비\s*고)").unwrap(),
        sent: Regex::new(r"다\s*(?:\.|$)").unwrap(),
        sent_end: Regex::new(r"다\.\s*$").unwrap(),
        word: Regex::new(r"[가-힣]+").unwrap(),
        word_end: Regex::new(r"[가-힣]+$").unwrap(),
        word_start: Regex::new(r"^[가-힣]+").unwrap(),
        mark: Regex::new(r"^\s*(?:\d{1,2}\.(?:[^0-9]|$)|[가-하]\.|\d{1,2}\)|[가-하]\)|\(\d{1,2}\)|\([가-하]\)|[※■◦○●□·∙*])\s*").unwrap(),
        split_branch: Regex::new(r"(제\s?\d+조의)\s+(\d{1,2}(?:제\d|\s?(?:에|및|와|의|ㆍ|·|,|\))))").unwrap(),
        // 괄호 앞 공백은 수평 공백만 허용한다: `\s*`는 개행을 넘어 다음 줄
        // `[부속서]` 마커·`（1）` 항 표지를 조 머리로 삼킨다 (PR #56 NB-2).
        // 제목 괄호는 1단 중첩(`(우편물(EMS)의 취급)`)까지 소비한다 (BLK-2c).
        trty_art: Regex::new(r"(?m)^[^\S\r\n]*제[^\S\r\n]*(\d{1,3})[^\S\r\n]*조(?:의[^\S\r\n]*(\d{1,2}))?(?:[^\S\r\n]*\[[^\[\]\r\n]*(?:\[[^\[\]\r\n]*\][^\[\]\r\n]*)*\]|[^\S\r\n]*\([^()\r\n]*(?:\([^()\r\n]*\)[^()\r\n]*)*\)|[^\S\r\n]*（[^（）\r\n]*(?:（[^（）\r\n]*）[^（）\r\n]*)*）)?[:：]?[^\S\r\n]*").unwrap(),
        trty_para: Regex::new(r"(?m)^[ \t]*(\d{1,2})\.\s+").unwrap(),
        trty_item: Regex::new(r"(?m)^[ \t]*(?:[가-하]\.|\([a-zA-Z가-하]\)|\(\d{1,2}\)|[a-zA-Z]\))\s+").unwrap(),
        trty_sub: Regex::new(r"(?m)^[ \t]*\((\d{1,2}|[ivxIVX]{1,4})\)\s+").unwrap(),
        fam_tail: Regex::new(r"(?:시행령|시행규칙)$").unwrap(),
        fam_space: Regex::new(r"\s+").unwrap(),
        decc_head_start: Regex::new(r"^(?:사\s*건\s*명|사\s*건\s*번\s*호|사\s*건)\s+").unwrap(),
        decc_result: Regex::new(r"재결결과\s+(?:일부\s*인용|각하[·ㆍ/]기각|기각|인용|각하|취하|기타|각하·인용)(?:\s+|$)").unwrap(),
        decc_upper_org: Regex::new(r"(?:직근상급기관|처분청|피청구인)\s+\S+\s+").unwrap(),
        decc_date_end: Regex::new(r"재결일자\s+\d{4}[-.]\s*\d{1,2}[-.]\s*\d{1,2}\.?(?:\s+|$)").unwrap(),
        case_party_head: Regex::new(r"^(?:청\s*구\s*인|피\s*청\s*구\s*인|대\s*리\s*인|선정대표자|제청법원|제청신청인|참\s*가\s*인|재결일자)(?:\s|:|$)").unwrap(),
        detc_party_tail: Regex::new(r"(?:\.\s+|\n)\s*(?:청\s*구\s*인|제청법원|제청신청인)(?:\s|:)").unwrap(),
        case_addr_line: Regex::new(r"(?:서울특별시|부산광역시|대구광역시|인천광역시|광주광역시|대전광역시|울산광역시|세종특별자치시|경기도|강원도|강원특별자치도|충청북도|충청남도|전라북도|전북특별자치도|전라남도|경상북도|경상남도|제주특별자치도)\s+\S+").unwrap(),
    })
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(s, "{:02x}", b);
    }
    s
}

/// HTML 줄바꿈은 `\n`으로, 나머지 태그는 공백으로 지운다.
pub fn plain(text: &str) -> String {
    let r = rx();
    let s = r.hidden_span.replace_all(text, " ");
    let s = r.br.replace_all(&s, "\n");
    let s = r.tag.replace_all(&s, " ");
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#8228;", "․")
        .replace("&middot;", "·")
        .replace("&amp;", "&")
}

/// 높임말 종결(`…할 수 없습니다`)을 평서형(`…할 수 없다`)으로 바꾼다.
pub fn plain_style(text: &str) -> String {
    let r = rx();
    let base = text.replace("않습니다", "않는다");
    let s = r.polite.replace_all(&base, |caps: &regex::Captures| {
        let ch = caps[1].chars().next().unwrap();
        let tail = &caps[2];
        if ch == '습' {
            return format!("다{tail}");
        }
        let code = ch as u32;
        if !(0xAC00..=0xD7A3).contains(&code) {
            return caps[0].to_string();
        }
        if (code - 0xAC00) % 28 != 17 {
            return caps[0].to_string();
        }
        let replaced = if ch == '입' || ch == '닙' {
            char::from_u32(code - 17).unwrap_or(ch)
        } else {
            char::from_u32(code - 13).unwrap_or(ch)
        };
        format!("{replaced}다{tail}")
    });
    r.su_neun.replace_all(&s, "수 $1").into_owned()
}

/// 문단 머리(`[1]`, `가.`, `1.`)로 나눈 글 덩어리.
pub fn blocks(text: &str) -> Vec<String> {
    let r = rx();
    let mut cuts: Vec<usize> = r.head.find_iter(text).map(|m| m.start()).collect();
    if cuts.is_empty() || cuts[0] > 0 {
        cuts.insert(0, 0);
    }
    let mut out = Vec::new();
    for i in 0..cuts.len() {
        let a = cuts[i];
        let b = if i + 1 < cuts.len() { cuts[i + 1] } else { text.len() };
        let chunk = &text[a..b];
        let stripped = r.head.replace(chunk, "");
        let joined = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
        if !joined.is_empty() {
            out.push(joined);
        }
    }
    out
}

/// 본문에서 `(주문 구간, 이유 구간)`을 분리한다. 주문 머리와 이유 머리가 순서대로 있을 때만 분리한다.
fn split_jumun_and_iyu(text: &str) -> Option<(String, String)> {
    let r = rx();
    let start = r.jumun_start.find(text)?;
    let rest = &text[start.end()..];
    let end = r.jumun_end.find(rest)?;
    Some((
        rest[..end.start()].trim().to_string(),
        rest[end.end()..].trim().to_string(),
    ))
}

/// 본문에서 주문 구간만 추출한다. 이유 머리가 뒤따를 때만 읽는다.
pub fn jumun(text: &str) -> String {
    split_jumun_and_iyu(text)
        .map(|(j, _)| j)
        .unwrap_or_default()
}

/// 단기(檀紀) 연도 -> 서기 연도 환원 오프셋. prec 선고일자는 단기 연도(서기+2333)로
/// 들어오므로 `valid_ymd`의 `DANGI_MIN_GY..=2200` 게이트에 걸려 빈 문자열이 된다 (#118 validNB-2b).
/// `klaw-fetch`의 단기 허용 경계(`xml_util.rs`)가 이 상수를 그대로 참조한다 (#126).
pub const DANGI_OFFSET: u32 = 2333;

/// 단기 환원 하한(서기 연도). `valid_ymd`의 서기 하한(`DANGI_MIN_GY..=2200`)과 같으며,
/// `klaw-fetch`의 단기 허용 경계(`xml_util.rs`의 `want_year < DANGI_MIN_GY` 거부)가
/// 이 상수를 그대로 참조해 fetch 허용 범위와 kdocs 환원 하한을 일치시킨다 (#131).
pub const DANGI_MIN_GY: u32 = 1900;

/// 단기 환원 상한(서기 연도). `klaw-fetch`의 단기 허용 경계(`xml_util.rs`의
/// `want_year > DANGI_MAX_GY` 거부)가 이 상수를 그대로 참조한다 — 이보다 큰
/// 서기 연도로 환원하면 fetch가 거부하는 날짜를 kdocs가 침묵 환원한다
/// (#118 validNB-1, 상수 단일화 #126).
pub const DANGI_MAX_GY: u32 = 1961;

/// `valid_ymd` 게이트를 통과하지 못하는 연도 중 단기 연도만 서기 연도로 환원한다.
/// 환원 실패(달력 불능·범위 밖·상한 초과)는 입력을 그대로 돌려준다.
///
/// 하한 `DANGI_MIN_GY`는 `valid_ymd`의 하한(`DANGI_MIN_GY..=2200`)과 같은 상수이므로
/// 논리적으로 중복이다 — `gy < DANGI_MIN_GY`면 `valid_ymd`가 이미 거짓이어서
/// `gy <= DANGI_MAX_GY && valid_ymd(gy, m, d)`와 결과가 같다(#137 validNB-1).
/// 실질 제약은 상한 `DANGI_MAX_GY`뿐이며(`valid_ymd`는 2200까지 허용), 하한 표기는
/// fetch 단기 허용 경계와 kdocs 환원 하한을 한 상수로 묶어 두는 가독성·방어
/// 목적으로 남긴다. 동등성은
/// `test_normalize_ymd_min_gy_guard_is_redundant_with_valid_ymd`로 고정한다.
fn normalize_ymd(y: u32, m: u32, d: u32) -> (u32, u32, u32) {
    if y > 2200 && y >= DANGI_OFFSET {
        let gy = y - DANGI_OFFSET;
        if (DANGI_MIN_GY..=DANGI_MAX_GY).contains(&gy) && valid_ymd(gy, m, d) {
            return (gy, m, d);
        }
    }
    (y, m, d)
}

fn valid_ymd(y: u32, m: u32, d: u32) -> bool {
    if !(DANGI_MIN_GY..=2200).contains(&y) || !(1..=12).contains(&m) || d == 0 {
        return false;
    }
    let max_d = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0) {
                29
            } else {
                28
            }
        }
        _ => 0,
    };
    d <= max_d
}

/// 8자리 날짜(`YYYYMMDD`) 추출. `2022.8.29.` 등 한 자리 월·일과 전각 숫자도 정규화하며,
/// `2023.0.0.`·`20230230` 같은 달력 불능 날짜는 빈 문자열로 걸러낸다 (#493).
/// 게이트(`DANGI_MIN_GY..=2200`) 밖의 단기 연도는 `normalize_ymd`로 서기 연도에 환원한다 (#118 validNB-2b).
fn doc_date(raw: &str) -> String {
    let ascii_norm: String = raw
        .trim()
        .chars()
        .map(|c| {
            crate::py::decimal_value(c)
                .and_then(|d| char::from_digit(d, 10))
                .unwrap_or(c)
        })
        .collect();
    let t = ascii_norm.as_str();
    for c in rx().date_sep.captures_iter(t) {
        let y: u32 = c[1].parse().unwrap_or(0);
        let m: u32 = c.get(2).or_else(|| c.get(4)).and_then(|g| g.as_str().parse().ok()).unwrap_or(0);
        let d: u32 = c.get(3).or_else(|| c.get(5)).and_then(|g| g.as_str().parse().ok()).unwrap_or(0);
        let (y, m, d) = normalize_ymd(y, m, d);
        if valid_ymd(y, m, d) {
            return format!("{y:04}{m:02}{d:02}");
        }
    }
    let bytes = t.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let len = j - i;
            if matches!(len, 8 | 12 | 14) {
                let run = &t[i..j];
                let y: u32 = run[0..4].parse().unwrap_or(0);
                let m: u32 = run[4..6].parse().unwrap_or(0);
                let d: u32 = run[6..8].parse().unwrap_or(0);
                let (y, m, d) = normalize_ymd(y, m, d);
                if valid_ymd(y, m, d) {
                    // 환원된 연도를 반영해 재조립한다(원문 부분문자열 반환 금지, #118 validNB-2b).
                    return format!("{y:04}{m:02}{d:02}");
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    String::new()
}

/// 법령명 정규화 가족 키 (`ksemcheck.family_key`와 동일).
fn family_key(name: &str) -> String {
    let r = rx();
    let n = r.fam_space.replace_all(name.trim(), "");
    let n = r.fam_tail.replace(&n, "");
    n.into_owned()
}

const LEVEL_TABLE: &[(&str, i64)] = &[
    ("중앙선거관리위원회규칙", 3),
    ("헌법재판소규칙", 3),
    ("대법원규칙", 3),
    ("감사원규칙", 3),
    ("대통령령", 2),
    ("국회규칙", 3),
    ("총리령", 3),
    ("헌법", 0),
    ("법률", 1),
    ("부령", 3),
    ("훈령", 4),
    ("예규", 4),
    ("고시", 4),
    ("공고", 4),
    ("지침", 4),
    ("조례", 5),
    ("규칙", 6),
];

pub(crate) fn level_of_statute(kind: &str, name: &str) -> i64 {
    level_of(kind, name)
}

/// 법령 위계 번호 (`klaw-rec::text::level_of`와 최장 일치 규칙을 맞추되, 학칙·공단 규정 폴백은 4로 둔다).
fn level_of(kind: &str, name: &str) -> i64 {
    let kd = kind.trim();
    if name == "대한민국헌법" || kd == "헌법" {
        return 0;
    }
    let cs: Vec<char> = kd.chars().collect();
    if cs.len() == 5 && cs[0] == 'C' && cs[1..].iter().all(|&c| crate::py::is_decimal(c)) {
        return if kd == "C0001" { 5 } else { 6 };
    }
    if matches!(kd, "학칙" | "학교규정" | "학교규칙" | "규정" | "내규" | "세칙" | "요령")
        || kd.starts_with("학교")
        || kd.contains("공단")
        || kd.contains("공공기관")
    {
        return 4;
    }
    for &(k, lv) in LEVEL_TABLE {
        if kd == k {
            return lv;
        }
    }
    for &(k, lv) in LEVEL_TABLE {
        if kd.contains(k) {
            return lv;
        }
    }
    let n = name.trim();
    if n.ends_with("시행령") {
        2
    } else if n.ends_with("시행규칙") {
        3
    } else if n.ends_with("조례") {
        5
    } else if n.ends_with("법") || n.ends_with("법률") {
        1
    } else {
        4
    }
}

fn is_hidden_span(n: Node) -> bool {
    if !n.is_element() || !n.tag_name().name().eq_ignore_ascii_case("span") {
        return false;
    }
    n.attribute("style").is_some_and(|st| {
        let compact: String = st
            .chars()
            .filter(|c| !c.is_whitespace())
            .flat_map(|c| c.to_lowercase())
            .collect();
        compact.contains("display:none")
    })
}

fn collect_elem_text(n: Node, out: &mut String) {
    // 깊은 중첩은 `check_depth` 가 먼저 거부하므로(roxmltree 해석기 자체가 재귀다) 이 재귀는 1024 겹을 넘지 않는다.
    for ch in n.children() {
        if ch.is_text() {
            if let Some(t) = ch.text() {
                out.push_str(t);
            }
        } else if ch.is_element() {
            if is_hidden_span(ch) {
                out.push(' ');
                continue;
            }
            let tag = ch.tag_name().name();
            if tag.eq_ignore_ascii_case("br") {
                out.push('\n');
            } else if tag.eq_ignore_ascii_case("p")
                || tag.eq_ignore_ascii_case("div")
                || tag.eq_ignore_ascii_case("li")
                || tag.eq_ignore_ascii_case("tr")
            {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                collect_elem_text(ch, out);
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            } else {
                if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                    out.push(' ');
                }
                let before = out.len();
                collect_elem_text(ch, out);
                if out.len() > before && !out.ends_with(char::is_whitespace) {
                    out.push(' ');
                }
            }
        }
    }
}

fn elem_text(n: Node) -> String {
    let mut out = String::new();
    collect_elem_text(n, &mut out);
    out
}

fn tag_text_joined(root: Node, tag: &str) -> String {
    let mut parts = Vec::new();
    for n in root.descendants() {
        if n.is_element() && n.tag_name().name() == tag {
            let t = elem_text(n);
            if !t.trim().is_empty() {
                parts.push(t);
            }
        }
    }
    parts.join("\n")
}

fn first_tag_text(root: Node, tag: &str) -> String {
    for n in root.descendants() {
        if n.is_element() && n.tag_name().name() == tag {
            let t = elem_text(n);
            let s = t.trim();
            if !s.is_empty() {
                return s.to_string();
            }
        }
    }
    String::new()
}

fn child_text(parent: Node, tag: &str) -> String {
    for ch in parent.children() {
        if ch.is_element() && ch.tag_name().name() == tag {
            return strip(&elem_text(ch)).to_string();
        }
    }
    String::new()
}

fn cited_names(text: &str) -> BTreeSet<String> {
    let r = rx();
    let mut out = BTreeSet::new();
    for caps in r.quoted_law.captures_iter(text) {
        let nm = caps[1].trim();
        if !nm.is_empty() {
            out.insert(nm.to_string());
        }
    }
    for caps in r.bare_law.captures_iter(text) {
        let nm = caps[1].trim();
        if !nm.is_empty() {
            out.insert(nm.to_string());
        }
    }
    out
}

fn make_section(sec_name: &str, paras: Vec<String>, num: i64, title: String, no_sem: bool) -> Art {
    let code = sec_code(sec_name) * SEC + num;
    let ps = paras
        .into_iter()
        .enumerate()
        .map(|(i, text)| Para {
            no: Int::Small((i + 1) as i64),
            text,
            items: vec![],
            deleted: false,
        })
        .collect();
    let art_text = if no_sem { title.clone() } else { String::new() };
    Art {
        code: Int::Small(code),
        title,
        text: art_text,
        deleted: false,
        paras: ps,
        effective: Some(String::new()),
        note_date: None,
        note_detc: vec![],
        fine_text: None,
        no_sem,
        // klaw-verify#103: 이유·전문만 항까지 제외한다. 별표·서식·부록·relation은
        // no_sem=true여도 항 내용을 분석하는 기존 동작을 유지한다.
        no_sem_paras: sec_is_no_sem(sec_name),
        own_name: None,
    }
}

fn base_doc_law(path: &str, sha256: String, doc: &str) -> Law {
    let file = Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string());
    Law {
        file,
        sha256,
        id: String::new(),
        name: String::new(),
        kind: String::new(),
        effective: String::new(),
        prom_date: String::new(),
        org: String::new(),
        articles: vec![],
        amendment: String::new(),
        roundtrip_checked: 0,
        roundtrip_ok: 0,
        structure: "doc",
        eff_clause: None,
        addendum: String::new(),
        addendum_date: String::new(),
        base_date: String::new(),
        add_signals: None,
        annex_known: false,
        annex_unsure: false,
        annexes: vec![],
        expiry: crate::expiry::Expiry::empty(),
        context: false,
        doc: Some(doc.to_string()),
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
        // 비법령 문서에는 법령 부칙이 없어 add_signals·eff_clause·expiry 검사가 빠진다. 조용히 빠지지 않게 표시를 남긴다 (#843).
        skipped_checks: vec!["add_signals", "eff_clause", "expiry"],
    }
}

#[allow(dead_code)]
fn first_nonempty_joined(root: Node, tags: &[&str]) -> String {
    for &t in tags {
        let v = tag_text_joined(root, t);
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    String::new()
}

/// 판결·결정·재결 블록에서 비규범 사건표/당사자 인적사항 헤더를 제거한다.
fn has_pred_end(s: &str) -> bool {
    let t = s.trim_end_matches([' ', '.', '"', '\'', '”', '’', '」', '』']);
    t.ends_with('다') || t.ends_with('라') || t.ends_with('함') || t.ends_with('됨') || t.ends_with('음') || t.ends_with('임') || t.ends_with("사례")
}

const DOC_STAT_CLEANED_HEADER: &str = "cleanedHeader";

fn add_cleaned_header_stat(st: &mut BTreeMap<String, i64>, dropped: i64) {
    if dropped > 0 {
        *st.entry(DOC_STAT_CLEANED_HEADER.to_string()).or_insert(0) += dropped;
    }
}

fn clean_case_blocks(kind: &str, decc_clean: bool, raw_blocks: Vec<String>) -> Vec<String> {
    clean_case_blocks_with_stats(kind, decc_clean, raw_blocks).0
}

fn clean_case_blocks_with_stats(
    kind: &str,
    decc_clean: bool,
    raw_blocks: Vec<String>,
) -> (Vec<String>, i64) {
    let r = rx();
    let mut out = Vec::with_capacity(raw_blocks.len());
    let mut dropped: i64 = 0;
    for blk in raw_blocks {
        let mut s = blk.trim();
        if s.is_empty() {
            continue;
        }
        if decc_clean && r.decc_head_start.is_match(s) {
            if let Some(m) = r.decc_result.find(s) {
                s = s[m.end()..].trim();
                if r.decc_head_start.is_match(s) {
                    if let Some(m2) = r.decc_upper_org.find_iter(s).last() {
                        s = s[m2.end()..].trim();
                    }
                }
            } else if let Some(m) = r.decc_date_end.find(s) {
                s = s[m.end()..].trim();
            } else if !has_pred_end(s) {
                dropped += 1;
                continue;
            }
        }
        if s.is_empty() {
            dropped += 1;
            continue;
        }
        if kind == "detc" {
            if let Some(m) = r.detc_party_tail.find(s) {
                let tail = s[m.start() + 1..].trim();
                if !has_pred_end(tail) {
                    // 선행 trim된 블록에서 '.' 포함 앞부분(또는 내부 '\n' 앞 비공백)이 남으므로 s는 비지 않는다.
                    s = s[..m.start() + 1].trim();
                }
            }
        }
        if (decc_clean || kind == "detc") && !has_pred_end(s) {
            if r.case_party_head.is_match(s)
                || (r.case_addr_line.is_match(s) && s.split_whitespace().count() <= 20)
            {
                dropped += 1;
                continue;
            }
        }
        out.push(s.to_string());
    }
    (out, dropped)
}

fn is_trty_heading(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t.split_whitespace().count() > 12 {
        return false;
    }
    // 쉼표·세미콜론으로 끝나는 줄은 다음 줄로 이어지는 본문 조각이지
    // 표제가 아니다. 이를 표제로 보면 무제목 문맥이 깨져 다음 조의
    // 인용 조건문 구제와 붙여쓰기 조 머리까지 연쇄 탈락한다
    // (PR #56 BLK 잔여 `4116`).
    if t.ends_with('.')
        || t.ends_with('。')
        || t.ends_with(',')
        || t.ends_with(';')
        || has_pred_end(t)
        || t.ends_with(" 것")
    {
        return false;
    }
    true
}

fn parse_trty_items(pchunk: &str, it_matches: &[regex::Captures<'_>], r: &Rx) -> (String, Vec<Item>) {
    let head = pchunk[..it_matches[0].get(0).unwrap().start()]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut its = Vec::new();
    for k in 0..it_matches.len() {
        let im = it_matches[k].get(0).unwrap();
        let i_end = if k + 1 < it_matches.len() {
            it_matches[k + 1].get(0).unwrap().start()
        } else {
            pchunk.len()
        };
        let ichunk = pchunk[im.end()..i_end].trim();
        let sub_matches: Vec<_> = r.trty_sub.captures_iter(ichunk).collect();
        let (itext, subs) = if sub_matches.is_empty() {
            (ichunk.split_whitespace().collect::<Vec<_>>().join(" "), vec![])
        } else {
            let ihead = ichunk[..sub_matches[0].get(0).unwrap().start()]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let mut sbs = Vec::new();
            for l in 0..sub_matches.len() {
                let sm = sub_matches[l].get(0).unwrap();
                let s_end = if l + 1 < sub_matches.len() {
                    sub_matches[l + 1].get(0).unwrap().start()
                } else {
                    ichunk.len()
                };
                let stext = ichunk[sm.end()..s_end]
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let sdel = crate::sub_deleted(&stext);
                sbs.push(Sub { no: Int::Small((l + 1) as i64), text: stext, deleted: sdel });
            }
            (ihead, sbs)
        };
        let idel = crate::item_deleted(&itext);
        its.push(Item {
            no: Int::Small(((k + 1) as i64) * 1000),
            text: itext,
            subs,
            deleted: idel,
        });
    }
    (head, its)
}

fn first_any_tag_joined(root: Node, tags: &[&str]) -> String {
    for &t in tags {
        let s = tag_text_joined(root, t).trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    String::new()
}

fn has_meaningful_text(s: &str) -> bool {
    s.chars().any(|c| c.is_alphanumeric() || ('가'..='힣').contains(&c))
}

fn parse_case(kind: &str, root: Node, path: &str, sha: String) -> Option<Law> {
    if kind.ends_with("CgmExpc") && root.tag_name().name() == "CgmExpc" {
        return parse_list_catalog(kind, root, path, sha);
    }
    let spec = case_spec(kind)?;
    let did = first_any_tag_joined(root, spec.id_tags);
    if did.is_empty() {
        return None;
    }
    let no = first_any_tag_joined(root, spec.no_tags);
    let mut arts: Vec<Art> = Vec::new();
    let mut st: BTreeMap<String, i64> = BTreeMap::new();
    let mut seen_texts: BTreeMap<String, usize> = BTreeMap::new();

    for &(tags, sec_name) in spec.secs {
        let mut chosen_blks = Vec::new();
        for &tag in tags {
            let raw = tag_text_joined(root, tag);
            let t = plain_style(&plain(&raw));
            if !has_meaningful_text(&t) {
                continue;
            }
            let (blks, dropped) = clean_case_blocks_with_stats(kind, spec.decc_clean, blocks(&t));
            add_cleaned_header_stat(&mut st, dropped);
            if !blks.is_empty() {
                chosen_blks = blks;
                break;
            }
        }
        if !chosen_blks.is_empty() {
            let sig = chosen_blks.join("\n");
            let no_sem = sec_is_no_sem(sec_name);
            if let Some(&idx) = seen_texts.get(&sig) {
                // 동일 텍스트가 이미 방출된 경우 중복 섹션은 만들지 않되, 판시사항(18)이 먼저
                // 나와 판결요지·결정요지(2·3) 섹션 코드를 가로채지 않도록 요지 섹션으로 대체한다 (INV-10).
                if matches!(sec_name, "판결요지" | "결정요지")
                    && arts[idx].code == Int::Small(18 * SEC)
                {
                    arts[idx] = make_section(sec_name, chosen_blks, 0, String::new(), false);
                }
            } else {
                seen_texts.insert(sig, arts.len());
                arts.push(make_section(sec_name, chosen_blks, 0, String::new(), no_sem));
            }
        }
    }
    if let Some(whole_tag) = spec.whole {
        let full = plain(&tag_text_joined(root, whole_tag));
        let mut emitted_order = false;
        if let Some((j, iyu_raw)) = split_jumun_and_iyu(&full) {
            if !j.is_empty() {
                let (jblks, j_dropped) =
                    clean_case_blocks_with_stats(kind, spec.decc_clean, blocks(&j));
                if !jblks.is_empty() {
                    emitted_order = true;
                    add_cleaned_header_stat(&mut st, j_dropped);
                    let j_raw_sig = jblks.join("\n");
                    let j_style_sig =
                        clean_case_blocks(kind, spec.decc_clean, blocks(&plain_style(&j)))
                            .join("\n");
                    let order_idx = arts.len();
                    seen_texts.entry(j_raw_sig).or_insert(order_idx);
                    if !j_style_sig.is_empty() {
                        seen_texts.entry(j_style_sig).or_insert(order_idx);
                    }
                    arts.push(make_section("주문", jblks, 0, String::new(), false));

                    let iyu_styled = plain_style(&iyu_raw);
                    if has_meaningful_text(&iyu_styled) {
                        let (iblks, i_dropped) =
                            clean_case_blocks_with_stats(kind, spec.decc_clean, blocks(&iyu_styled));
                        add_cleaned_header_stat(&mut st, i_dropped);
                        if !iblks.is_empty() {
                            let isig = iblks.join("\n");
                            if !seen_texts.contains_key(&isig) {
                                seen_texts.insert(isig, arts.len());
                                arts.push(make_section("이유", iblks, 0, String::new(), true));
                            }
                        }
                    }
                }
            }
        }
        if !emitted_order && !full.trim().is_empty() {
            *st.entry("noOrder".to_string()).or_insert(0) += 1;
            let full_styled = plain_style(&full);
            if has_meaningful_text(&full_styled) {
                let (fblks, f_dropped) =
                    clean_case_blocks_with_stats(kind, spec.decc_clean, blocks(&full_styled));
                add_cleaned_header_stat(&mut st, f_dropped);
                if !fblks.is_empty() {
                    let fsig = fblks.join("\n");
                    if !seen_texts.contains_key(&fsig) {
                        seen_texts.insert(fsig, arts.len());
                        arts.push(make_section("전문", fblks, 0, String::new(), true));
                    }
                }
            }
        }
    }
    for &tag in spec.skip {
        let present = if !tag_text_joined(root, tag).trim().is_empty() { 1 } else { 0 };
        *st.entry(format!("skipped:{tag}")).or_insert(0) += present;
    }

    let all_said = arts
        .iter()
        .flat_map(|a| a.paras.iter().map(|p| p.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    let sem_said = arts
        .iter()
        .filter(|a| !a.no_sem)
        .flat_map(|a| a.paras.iter().map(|p| p.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    let refs = plain(
        &spec
            .extra
            .iter()
            .map(|t| tag_text_joined(root, t))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    let mut names = cited_names(&all_said);
    names.extend(cited_names(&refs));
    let fams: Vec<String> = names
        .into_iter()
        .map(|n| family_key(&n))
        .filter(|k| !k.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    if arts.is_empty() {
        *st.entry("emptyBody".to_string()).or_insert(0) += 1;
    }
    // INV-05: 규범 활성 섹션(!no_sem: 판시사항·요지·회답·주문)이 있을 때는 이유·전문(no_sem=true)의
    // 반대의견·입법연혁 구법 언급이 문서 전체를 old_version=true로 오염시키지 않게 격리한다.
    let old_ver_said = if arts.iter().any(|a| !a.no_sem) {
        &sem_said
    } else {
        &all_said
    };
    let combined = format!("{old_ver_said}\n{refs}");
    let old_ver = rx().old_ver.is_match(&combined);
    let dt = doc_date(&first_any_tag_joined(root, spec.date_tags));
    let reg_dt = if dt.is_empty() && kind.ends_with("CgmExpc") {
        let rd = doc_date(&first_any_tag_joined(root, &["등록일시", "등록일자"]));
        if !rd.is_empty() {
            *st.entry("regDateFallback".to_string()).or_insert(0) += 1;
            Some(rd)
        } else {
            None
        }
    } else {
        None
    };
    let org = spec
        .org_tag
        .map(|t| first_tag_text(root, t))
        .unwrap_or_default();
    let kname = kind_name(kind);
    let display_no = if no.is_empty() { &did } else { &no };

    let mut law = base_doc_law(path, sha, kind);
    // 사건 문서는 자기 별표 목록이 없지만 본문 별표 인용 검사는 돌아야 한다.
    // known=false 면 소비자 검사가 통째로 빠지고, unsure 가 없으면 A등급으로 단정된다 (#15).
    law.annex_known = true;
    law.annex_unsure = true;
    law.id = format!("{}{}", kind.to_uppercase(), did);
    law.name = format!("{kname} {display_no}");
    law.kind = kname.to_string();
    law.org = org;
    law.articles = arts;
    law.doc_date = Some(dt);
    law.reg_date = reg_dt;
    law.old_version = Some(old_ver);
    law.own_name = Some(String::new());
    law.level = Some(CASE_LEVEL);
    law.case_atom = Some(format!("사안: {kname} {no} ({did})"));
    law.fams = Some(fams);
    law.doc_stats = Some(st);
    if refs.contains("이하") {
        law.alias_text = Some(refs);
    }
    Some(law)
}

fn is_trty_section_heading_line(trimmed: &str) -> bool {
    static BRACKET_RX: OnceLock<Regex> = OnceLock::new();
    static KO_HEAD_RX: OnceLock<Regex> = OnceLock::new();
    static EN_HEAD_RX: OnceLock<Regex> = OnceLock::new();
    if trimmed.is_empty() || trimmed.len() > 120 {
        return false;
    }
    let br = BRACKET_RX.get_or_init(|| {
        Regex::new(r"^\[(?:부속서|의정서|부록|별첨|부칙)(?:[^\]]{0,40})\]$").unwrap()
    });
    if br.is_match(trimmed) {
        return true;
    }
    // 문장 종결(다./한다./함.)로 끝나는 본문 줄은 부속서/별첨 표제가 아니다 (#631).
    if trimmed.ends_with("다.") || trimmed.ends_with("함.") {
        return false;
    }
    let ko = KO_HEAD_RX.get_or_init(|| {
        Regex::new(
            r"^(?:부속서|의정서|부록|별첨|부칙)(?:\s+(?:제\s*\d+\s*호|[0-9]+(?:[-.][0-9]+)?|[IVXivx]{1,6}|[A-Za-z]|[가-하])|\s*[0-9]+(?:[-.][0-9]+)?)?(?:\s*[:\-–—]\s*[^\n]{1,60})?$",
        )
        .unwrap()
    });
    if ko.is_match(trimmed) {
        return true;
    }
    let en = EN_HEAD_RX.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:ANNEX|PROTOCOL|APPENDIX)(?:\s+(?:NO\.?\s*)?(?:[0-9]+(?:[-.][0-9]+)?|[IVX]{1,6}|[A-Z]))?(?:\s*[:\-–—]\s*[^\n]{1,60})?$",
        )
        .unwrap()
    });
    en.is_match(trimmed)
}

fn find_trty_section_marker(gap: &str) -> Option<usize> {
    // gap 첫 줄은 직전 조 머리와 같은 줄의 제목(`제2조  부속서`)이라
    // 독립 섹션 구분선이 아니다. 첫 개행 이후 줄만 검사한다.
    let mut offset = 0usize;
    for (i, line) in gap.split('\n').enumerate() {
        if i == 0 {
            offset += line.len() + 1;
            continue;
        }
        if is_trty_section_heading_line(line.trim()) {
            return Some(offset);
        }
        offset += line.len() + 1;
    }
    None
}

/// 인용 계속부의 강도. `Strong`은 표제일 수 없는 형태(각 호+조사, 열거,
/// 외의/중, 독립 조사, 제M항/호/목)이고, `Ambiguous`는 조약 무괄호 표제와
/// 겹치는 형태(제M조… 표제, 본문·전문·규정 명사구 표제)라 기대 조 번호와
/// 표제형 줄일 때만 조 머리로 인정한다 (PR #56 BLK-2).
#[derive(Clone, Copy, PartialEq, Eq)]
enum TrtyCitation {
    Strong,
    Ambiguous,
}

/// 조 머리 뒤에 이어지는 인용 계속부인가 (ingest#15).
/// 법령 경로 `art_citation_line`(#581·#623·#629)의 조약판이다: 공백 뒤
/// `제M항/호/목`, `각 호/항/목`(+조사), 열거 `,`·`·`, `외의`·`중`,
/// `및·또는·내지·부터·까지`, 독립 조사 토큰(`제3조 의 규정`)은 인용 행이다.
/// `제M조…`와 `본문·단서·전단·후단·전문·후문·규정` 명사구는 조약 표제
/// (`제7조 전문가`, `제10조 제6조부터 … 예외`, `제7조 본문 개정 절차`)와
/// 겹쳐 `Ambiguous`로 돌려준다. 지시 대명사 `이`(`제2조 이 조약은 …`)는
/// 본문 시작이라 제외한다(#623).
fn trty_citation_continuation(rest: &str) -> Option<TrtyCitation> {
    // NBSP·전각 공백 같은 비줄바꿈 공백은 정규식이 소비하지 않으므로 여기서 걷어낸다.
    let rest = rest.trim_start_matches(|c: char| c.is_whitespace() && c != '\n' && c != '\r');
    // 열거 인용: `제10조(송금), 제12조…`, `제10조·제12조…`
    if rest.starts_with([',', '·', 'ㆍ', ';']) {
        return Some(TrtyCitation::Strong);
    }
    // 토큰 뒤 경계: 끝, 공백·줄바꿈, 문장부호
    fn boundary(s: &str) -> bool {
        s.is_empty()
            || s.chars().next().is_some_and(|c| {
                c.is_whitespace() || matches!(c, ',' | '.' | '·' | 'ㆍ' | ')' | ']' | '〉' | '」' | ';' | ':')
            })
    }
    const PARTICLES: &[&str] = &[
        "에서의", "에서는", "에서도", "에서만", "으로부터", "으로의", "으로는", "으로도",
        "에게서", "에게", "에의", "에는", "에도", "에만", "에서", "으로", "부터", "까지",
        "및", "또는", "에", "의", "을", "를", "은", "는", "이", "가", "와", "과", "로",
    ];
    fn particle_boundary(after: &str, particles: &[&str]) -> bool {
        boundary(after)
            || particles.iter().any(|part| {
                after.strip_prefix(part).is_some_and(boundary)
            })
    }
    // `제M항/호/목`은 인용, `제M조…`는 표제와 겹친다 (사이 공백 허용)
    if let Some(after_je) = rest.strip_prefix('제') {
        let t = after_je.trim_start_matches([' ', '\t']);
        let digits = t.len() - t.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits > 0 {
            let unit = t[digits..].trim_start_matches([' ', '\t']);
            if unit.starts_with(['항', '호', '목']) {
                return Some(TrtyCitation::Strong);
            }
            if unit.starts_with('조') {
                return Some(TrtyCitation::Ambiguous);
            }
        }
    }
    // `각 호/항/목/조`(+조사: `각 호의`, `각 항을`)은 인용이다
    if let Some(after_gak) = rest.strip_prefix('각') {
        let t = after_gak.trim_start_matches([' ', '\t']);
        if t.starts_with(['호', '항', '목'])
            && particle_boundary(&t['호'.len_utf8()..], PARTICLES)
        {
            return Some(TrtyCitation::Strong);
        }
        if t.starts_with('조') && particle_boundary(&t['조'.len_utf8()..], PARTICLES) {
            return Some(TrtyCitation::Strong);
        }
    }
    // `외의`·`중에`·`이외의` 인용 (`외국인`·`중재` 같은 표제 명사는 조사
    // 경계가 없어 걸리지 않는다)
    for tok in ["이외", "외", "중"] {
        if let Some(after) = rest.strip_prefix(tok) {
            if PARTICLES
                .iter()
                .any(|part| after.strip_prefix(part).is_some_and(boundary))
            {
                return Some(TrtyCitation::Strong);
            }
        }
    }
    // 명사구(표제와 겹침) + 선택적 조사, 접속·범위 토큰, 독립 조사 토큰
    const NOUNS: &[&str] = &["본문", "단서", "전단", "후단", "전문", "후문", "규정"];
    for tok in NOUNS {
        if let Some(after) = rest.strip_prefix(tok) {
            if particle_boundary(after, PARTICLES) {
                return Some(TrtyCitation::Ambiguous);
            }
        }
    }
    const TOKENS: &[&str] = &[
        "에서의", "에서는", "에서도", "에서만", "으로부터", "으로의", "으로는", "으로도",
        "에게서", "또는", "내지", "부터", "까지", "에게", "에의", "에는", "에도", "에만",
        "에서", "으로", "및", "에", "의", "을", "를", "은", "는", "와", "과", "로",
    ];
    for tok in TOKENS {
        if let Some(after) = rest.strip_prefix(tok) {
            if boundary(after) {
                return Some(TrtyCitation::Strong);
            }
        }
    }
    None
}

/// `Ambiguous` 계속부가 무괄호 표제 줄인가. 짧은 명사구 줄만 표제로 보고,
/// 문장형(서술 종결·문장부호·주제/목적격 조사·수식어로 끝나는 조각)은
/// 인용으로 남긴다: `전문가 및 증인`·`규정의 유형`·`제6조부터 제9조까지의
/// 규정에 대한 예외`는 표제, `규정에 따라 정한다`·`본문의 규정은 준용한다`·
/// `전문이 적용된다`는 인용이다.
fn is_trty_ambiguous_title_line(rest: &str) -> bool {
    let line = rest.lines().next().unwrap_or("").trim();
    if line.is_empty()
        || line.ends_with(['.', '。', ',', ';', ':'])
        || has_pred_end(line)
    {
        return false;
    }
    let words: Vec<&str> = line.split_whitespace().collect();
    if words.is_empty() || words.len() > 12 || line.chars().count() > 90 {
        return false;
    }
    // 주제·목적격 조사가 붙은 어절이 있으면 문장 조각이다 (`전문가`의 `가`는
    // 명사 일부라 제외한다)
    if words.iter().enumerate().any(|(i, w)| {
        w.chars().count() > 1
            && *w != "또는"
            && w.ends_with(['은', '는', '을', '를'])
            && !(w.ends_with('를')
                && words
                    .get(i + 1)
                    .is_some_and(|next| matches!(*next, "위한" | "위하여" | "위해")))
    }) {
        return false;
    }
    // `제M조…` 표제는 범위·연결·수식 표지(`부터/까지/내지/및/와/대한/따른`)
    // 가 있어야 한다. 표지 없는 `제4조의 규정` 같은 조각은 인용으로 남긴다.
    if line.starts_with('제')
        && line['제'.len_utf8()..].starts_with(|c: char| c.is_ascii_digit())
        && ![
            "부터", "까지", "내지", "및", "또는", "와", "과", "대한", "따른", "따라",
            "관한", "의한", "위한",
        ]
            .iter()
            .any(|marker| line.contains(marker))
    {
        return false;
    }
    // 수식어·접속 조각으로 끝나면 다음 줄로 이어지는 인용 조각이다.
    // 1음절 의존명사(`수`·`바`·`것`·`때`)는 독립 어절일 때만 조각이고,
    // `제한`·`권한`·`징수`·`보수` 같은 한자어 명사 제목을 오판하면 안 된다
    // (PR #56 BLK-2 잔여 ②). `한`도 2음절 명사(`제한`·`기한`·`상한`)는
    // 제목으로 보고, 3음절 이상 관형사형(`필요한`·`수행한`)만 조각으로 본다.
    let last = words[words.len() - 1].trim_end_matches([')', ']', '〉', '」', '』']);
    if ["수", "바", "것", "때"].contains(&last) {
        return false;
    }
    if last.chars().count() > 2
        && last.ends_with('한')
        && !["무제한", "최대한", "최소한"].contains(&last)
    {
        return false;
    }
    ![
        "따라", "의하여", "의해", "경우", "하는", "되는", "있는", "없는", "따른",
        "대한", "관한", "의한", "위하여", "위해", "대하여", "대해", "관하여",
        "관해", "불구하고",
    ]
    .iter()
    .any(|suffix| last.ends_with(suffix))
}

/// `Ambiguous` 계속부 줄이 문장형 본문인가. 무제목 조약에서 기대 조 머리
/// 직후 같은 줄 본문이 시작되는 형태(`제4조 제3조는 … 아니한다:`)를
/// 표제 조각(`제4조의 규정`)과 가른다 (PR #56 BLK-2 잔여 ③).
fn is_trty_sentence_line(rest: &str) -> bool {
    let line = rest.lines().next().unwrap_or("").trim();
    !line.is_empty()
        && (line.ends_with([':', '：', '.', '。'])
            || has_pred_end(line)
            || line
                .split_whitespace()
                .any(|w| w.chars().count() > 1 && w.ends_with(['은', '는', '을', '를'])))
}

/// 조 머리 뒤 인용부호(`「…」`·`『…』`)로 시작하는 줄이 표제인가.
/// 인용부호는 제목 내부 고유명사 표지라 제목 괄호로 소비하면 뒤의
/// `에 따른`·`및`가 인용 계속부로 오판된다 (PR #56 BLK-2 잔여 ①).
/// 닫는 인용부호 뒤가 표제 연결(`에 따른`·`에 관한`·`및`·`와`)이면
/// 표제, 인용 연결(`에 따라`·`의 규정`·주제 조사)이면 인용 행이다.
fn is_trty_quote_title_line(rest: &str) -> bool {
    let line = rest.lines().next().unwrap_or("").trim();
    let close = if line.starts_with('「') {
        '」'
    } else if line.starts_with('『') {
        '』'
    } else {
        return false;
    };
    let Some(close_pos) = line.find(close) else {
        return false;
    };
    let after = line[close_pos + close.len_utf8()..].trim_start();
    if after.is_empty() {
        return true;
    }
    if [
        "에 따라", "에 의하여", "에 의해", "의 규정", "의 본문", "의 전문", "은 ",
        "는 ", "을 ", "를 ", "에게", "에서",
    ]
    .iter()
    .any(|prefix| after.starts_with(prefix))
    {
        return false;
    }
    // 표제 연결(`에 따른`·`및`·`라는`)이어도 문장형 줄(`「파리협정」에
    // 따른 의무를 이행한다.`)은 인용 문장이다. 표제형 줄 조건을 함께
    // 통과해야 한다. `「무국적자」라는`의 `라는`은 주제 조사가 아니다.
    let title_like = !line.ends_with(['.', '。', ',', ';', ':'])
        && !has_pred_end(line)
        && !line.split_whitespace().any(|w| {
            w.chars().count() > 1
                && w.ends_with(['은', '는', '을', '를'])
                && !w.ends_with("라는")
                && !w.ends_with("이라는")
        });
    if ["에 따른", "에 관한", "에 대한", "에 의한", "및", "와 ", "과 ", "와", "과", "라는", "이라는"]
        .iter()
        .any(|prefix| after.starts_with(prefix))
    {
        return title_like;
    }
    title_like
}

/// `trty_art` 매칭이 실제 조 머리인가 (ingest#15).
/// 매칭 뒤 경계가 없으면 인용 행이다: `제10조에 따라`, `제3조제1항`,
/// `제1조약`, `제9조의2에 따라`처럼 조 번호 뒤에 글자가 붙은 행은
/// 법령 경로 `art_split`이 요구하는 경계(공백·줄끝·제목 괄호)가 없다.
/// 제목 괄호·콜론 뒤에 본문이 붙은 조(`제1조(목적)이 조약은 …`)는
/// 인용 계속부가 아닐 때만 조 머리로 인정한다. `Ambiguous` 계속부는
/// 기대 조 번호(다음 본칙·가지번호·섹션 첫 조)이며 표제형 줄일 때,
/// 콜론으로 끝나는 본문 도입 줄일 때, 또는 무제목 조약 문맥에서
/// 문장형 본문 줄일 때 조 머리로 인정한다. 괄호 병기 표제
/// (`제9조 (제138조의2 추가) 제138조에 따라 … 개정 절차`)도 표제형이면
/// 인정한다 (PR #56 BLK-2 잔여 ③).
fn is_trty_article_head(
    head_match: &str,
    rest: &str,
    expected_next: bool,
    untitled_context: bool,
) -> bool {
    if rest.is_empty() || rest.starts_with(['\n', '\r']) {
        return true;
    }
    let core = head_match.trim_end_matches(|c: char| c.is_whitespace() && c != '\n' && c != '\r');
    let separated = core.len() < head_match.len()
        || core.ends_with([')', ']', '）', '〉', ':', '：'])
        || rest.chars().next().is_some_and(|c| c.is_whitespace());
    if !separated {
        // 조 번호에 글자가 직접 붙었다. 정규식이 소비하지 못한 제목 괄호
        // 여는 문자만 조 머리로 인정하고, 그 밖의 붙은 글자는 인용이다.
        if rest
            .chars()
            .next()
            .is_some_and(|c| matches!(c, '〈' | '「' | '『' | '(' | '[' | '（'))
        {
            return true;
        }
        // `제 2 조투자의 …`처럼 조 번호 내부에 공백이 있는 표기는 조 머리
        // 형식 자체가 인용(`제1조약`)과 다르다. 기대 조 번호이고 붙은
        // 글자가 충돌 명사(`조약`·`조항`·`조치`·`조건`·`조세`·`조정`·
        // `조사`·`조달`·`조문`)·조사·`제M항`이 아니면 표제 붙여쓰기로
        // 인정한다 (PR #56 BLK-2 잔여 ④).
        // 공백 누락 표제(`제5조제품의 교환`, `제7조관세상의 평가`,
        // `제40조제 명`, `제3조각 체약국은`, `제25조이 개정협정`)도
        // 기대 조 번호이면 조 머리다. 실제 인용 접두(충돌 명사 첫 음절,
        // `제M항/호/목/조`, `각 호/항/목/조`, 조사 경계)만 차단한다.
        if !expected_next {
            return false;
        }
        let first = rest.chars().next().unwrap_or(' ');
        return !matches!(
            first,
            '약' | '항' | '치' | '건' | '세' | '정' | '사' | '달' | '문'
        ) && !first.is_ascii_digit()
            && trty_citation_continuation(rest).is_none();
    }
    // 인용부호로 시작하는 표제는 제목 괄호로 소비하지 않았으므로 여기서
    // 표제 연결인지 인용 연결인지 가른다 (잔여 ①). 무제목 문맥의 문장형
    // 본문은 인용부호가 본문 속 고유명사일 수 있어 함께 인정한다.
    let trimmed = rest.trim_start_matches(|c: char| c.is_whitespace() && c != '\n' && c != '\r');
    if trimmed.starts_with(['「', '『']) {
        // 무제목 문장형 구제도 인용 연결(`「파리협정」에 따라 …`)은
        // 차단한다. 닫는 인용부호 뒤 인용 접두가 있으면 인용 문장이다.
        let close = if trimmed.starts_with('「') { '」' } else { '』' };
        let citation_connection = trimmed
            .find(close)
            .map(|pos| trimmed[pos + close.len_utf8()..].trim_start())
            .is_some_and(|after| {
                [
                    "에 따라", "에 의하여", "에 의해", "의 규정", "의 본문", "의 전문",
                    "은 ", "는 ", "을 ", "를 ", "에게", "에서",
                ]
                .iter()
                .any(|prefix| after.starts_with(prefix))
            });
        return expected_next
            && (is_trty_quote_title_line(trimmed)
                || (untitled_context
                    && !citation_connection
                    && is_trty_sentence_line(trimmed)));
    }
    // 2음절 명사 자간 띄어쓰기 표제(`제15조 과 금`, `제6조 의 장`)는
    // 첫 음절이 독립 조사로 오인되면 안 된다.
    if expected_next {
        let line = trimmed.lines().next().unwrap_or("").trim();
        let mut chars = line.chars();
        let spaced_noun = matches!(chars.next(), Some(c) if ('가'..='힣').contains(&c))
            && chars.next().is_some_and(|c| c == ' ' || c == '\t')
            && matches!(chars.next(), Some(c) if ('가'..='힣').contains(&c))
            && chars.next().is_none();
        if spaced_noun {
            return true;
        }
    }
    match trty_citation_continuation(rest) {
        None => true,
        Some(TrtyCitation::Strong) => {
            // 무제목 조약의 연속 항 본문(`제1조 제1항. 각국 정부는 …`)은
            // 기대 조 머리 직후 항 표지+마침표로 시작한다.
            expected_next && untitled_context && {
                let t = trimmed.strip_prefix('제').unwrap_or("");
                let digits = t.len() - t.trim_start_matches(|c: char| c.is_ascii_digit()).len();
                digits > 0
                    && t[digits..].starts_with(['항', '호', '목'])
                    && t[digits + '항'.len_utf8()..].starts_with(['.', '．', ':', '：'])
            }
        }
        Some(TrtyCitation::Ambiguous) => {
            // 무제목 문장형 구제는 `제M조…` 시작 본문에만 적용한다.
            // `본문의 규정` 같은 명사구 자기인용은 인용으로 남긴다 (NB-1).
            let je_article = trimmed.strip_prefix('제').is_some_and(|t| {
                t.starts_with(|c: char| c.is_ascii_digit())
            });
            expected_next
                && (is_trty_ambiguous_title_line(rest)
                    || rest
                        .lines()
                        .next()
                        .is_some_and(|line| line.trim_end().ends_with([':', '：']))
                    || (untitled_context && je_article && is_trty_sentence_line(rest)))
        }
    }
}

/// 정규식이 제목 괄호로 소비한 `(1)`·`(a)`·`（1）` 같은 순수 항/호 표지를
/// 조 머리에서 떼어낸 길이. 표지는 본문에 남아야 하며 제목이 아니다
/// (PR #56 BLK-2 잔여 ③). 표지가 아니면 `None`이다.
fn trty_para_marker_head_len(head_match: &str) -> Option<usize> {
    // 가장 먼저 나오는 괄호만 본다. 제목 괄호 안의 `[1]` 같은 표지를
    // 떼어내면 제목이 깨진다.
    let (open_pos, open, close) = [('(', ')'), ('（', '）'), ('[', ']')]
        .into_iter()
        .filter_map(|(open, close)| head_match.find(open).map(|pos| (pos, open, close)))
        .min_by_key(|(pos, _, _)| *pos)?;
    let inner_start = open_pos + open.len_utf8();
    let close_rel = head_match[inner_start..].find(close)?;
    let inner = head_match[inner_start..inner_start + close_rel].trim();
    let is_marker = (!inner.is_empty()
        && inner.len() <= 2
        && inner.chars().all(|c| c.is_ascii_digit()))
        || (inner.chars().count() == 1
            && inner
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || "가나다라마바사아자차카타파하거너더러머버서어저처커터퍼허".contains(c)));
    is_marker.then_some(open_pos)
}

/// 제목 괄호가 정규식 소비 범위보다 깊게 중첩됐거나 `〈…〉`처럼 정규식이
/// 소비하지 않는 괄호면, 같은 줄에서 균형이 맞는 닫는 괄호까지의 길이를
/// 돌려준다. 닫히지 않으면 0이다 (제목이 줄을 넘으면 본문에 남긴다).
fn trty_title_tail_len(head_match: &str, rest: &str) -> usize {
    // `「…」`·`『…』`는 제목 내부 인용부호라 제목 괄호로 소비하지 않는다
    // (PR #56 BLK-2 잔여 ①). 소비하면 뒤의 `에 따른`·`및`가 인용
    // 계속부로 오판돼 실제 조 머리가 탈락한다.
    fn opener(c: char) -> Option<char> {
        match c {
            '(' => Some(')'),
            '（' => Some('）'),
            '[' => Some(']'),
            '〈' => Some('〉'),
            _ => None,
        }
    }
    let mut stack: Vec<char> = Vec::new();
    for c in head_match.chars() {
        if let Some(close) = opener(c) {
            stack.push(close);
        } else if stack.last() == Some(&c) {
            stack.pop();
        }
    }
    let line = rest.lines().next().unwrap_or("");
    if stack.is_empty() {
        // 정규식이 소비하지 않은 괄호 제목 (`제1조〈목적〉…`)
        let trimmed = line.trim_start_matches(|c: char| c.is_whitespace() && c != '\n');
        let Some(first) = trimmed.chars().next() else {
            return 0;
        };
        if opener(first).is_none() || head_match.contains(['(', '[', '（']) {
            return 0;
        }
    }
    let mut offset = 0usize;
    for c in line.chars() {
        offset += c.len_utf8();
        if let Some(close) = opener(c) {
            stack.push(close);
        } else if stack.last() == Some(&c) {
            stack.pop();
            if stack.is_empty() {
                return offset;
            }
        }
    }
    0
}

/// 조약 본문의 미치환 HTML 엔티티를 `plain()` 호환으로 치환한다 (PR #56
/// BLK-1). `parse_trty`는 `plain()`을 거치지 않아 CDATA·이중 이스케이프
/// 본문의 `제1조&nbsp; 제목`이 붙은 글자로 판정돼 정상 조약이 소실됐다.
/// 공백 엔티티(`&nbsp;` 대소문자 무관, `&amp;nbsp;`, `&#160;` 등)는
/// 공백으로, 나머지 `plain()` 엔티티는 같은 값으로 바꾼다.
fn normalize_trty_entities(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains('&') {
        return std::borrow::Cow::Borrowed(text);
    }
    fn space_entity(name: &str) -> bool {
        matches!(name, "nbsp" | "ensp" | "emsp" | "thinsp")
    }
    fn numeric_space(name: &str) -> bool {
        let value = if let Some(hex) = name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
            u32::from_str_radix(hex, 16).ok()
        } else if let Some(dec) = name.strip_prefix('#') {
            dec.parse::<u32>().ok()
        } else {
            None
        };
        matches!(
            value,
            Some(160 | 8194..=8202 | 8239 | 8287 | 12288)
        )
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos + 1..];
        // `&name;` 형태 (이름은 최대 10자)
        let semi = tail
            .char_indices()
            .take_while(|(i, c)| *i <= 10 && (c.is_ascii_alphanumeric() || *c == '#' || *c == ';'))
            .find(|(_, c)| *c == ';')
            .map(|(i, _)| i);
        // 세미콜론 없는 공백 엔티티 (`&nbsp제목`)도 인정한다
        let bare = ["nbsp", "ensp", "emsp", "thinsp"].iter().find(|name| {
            tail.len() > name.len()
                && tail
                    .get(..name.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(name))
                && !tail[name.len()..].starts_with(|c: char| c.is_ascii_alphanumeric())
        });
        if let Some(name) = bare.filter(|_| semi.is_none()) {
            out.push(' ');
            rest = &tail[name.len()..];
            continue;
        }
        let Some(semi) = semi else {
            out.push('&');
            rest = tail;
            continue;
        };
        let name = tail[..semi].to_ascii_lowercase();
        let after = &tail[semi + 1..];
        // 이중 이스케이프 공백 엔티티: `&amp;nbsp;`, `&amp;#160;`
        if name == "amp" {
            if let Some(inner_semi) = after.find(';').filter(|i| *i <= 10) {
                let inner = after[..inner_semi].to_ascii_lowercase();
                if space_entity(&inner) || numeric_space(&inner) {
                    out.push(' ');
                    rest = &after[inner_semi + 1..];
                    continue;
                }
            }
        }
        let replacement = if space_entity(&name) || numeric_space(&name) {
            Some(" ")
        } else {
            match name.as_str() {
                "lt" => Some("<"),
                "gt" => Some(">"),
                "quot" => Some("\""),
                "apos" | "#39" => Some("'"),
                "#8228" => Some("․"),
                "middot" => Some("·"),
                "amp" => Some("&"),
                _ => None,
            }
        };
        match replacement {
            Some(value) => out.push_str(value),
            None => {
                out.push('&');
                out.push_str(&tail[..=semi]);
            }
        }
        rest = after;
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

fn parse_trty_articles(raw_body: &str) -> (Vec<Art>, bool) {
    let r = rx();
    let normalized = normalize_trty_entities(raw_body);
    let raw_body: &str = &normalized;
    let body = if let Some(start) = raw_body.find("[본문]") {
        let rest = &raw_body[start + "[본문]".len()..];
        if let Some(end) = rest.find("[/본문]") {
            &rest[..end]
        } else {
            rest
        }
    } else {
        raw_body
    };
    // (매칭 시작, 본문 시작, 최종 code, section_idx, 이전 조문 절단 끝)
    let mut heads: Vec<(usize, usize, i64, i64, Option<usize>)> = Vec::new();
    let mut section_idx: i64 = 0;
    let mut prev_raw_code: i64 = 0;
    // 직전 조가 무제목(같은 줄·다음 줄 본문 시작)이었는가. 무제목 조약에서
    // 기대 조 머리 직후 문장형 본문을 인용과 가르는 문맥이다 (잔여 ③).
    let mut prev_untitled = false;
    for caps in r.trty_art.captures_iter(body) {
        let m = caps.get(0).unwrap();
        let main_n: i64 = caps[1].parse().unwrap_or(0);
        let sub_n: i64 = caps.get(2).and_then(|g| g.as_str().parse().ok()).unwrap_or(0);
        if main_n <= 0 {
            continue;
        }
        // ingest#15: 인용 행을 조 머리로 잡으면 가짜 조 뒤의 실제 조가
        // 역행 코드로 전부 건너뛰어져 조문 구조가 연쇄 소실된다.
        // 표제와 겹치는 계속부는 기대 조 번호일 때만 표제로 인정한다.
        let expected_next = if heads.is_empty() {
            main_n == 1 && sub_n == 0
        } else if let Some(&(_, prev_end, _, _, _)) = heads.last() {
            if find_trty_section_marker(&body[prev_end..m.start()]).is_some() {
                main_n == 1 && sub_n == 0
            } else if sub_n > 0 {
                main_n == prev_raw_code / 1000 && sub_n > prev_raw_code % 1000
            } else {
                main_n == prev_raw_code / 1000 + 1
            }
        } else {
            false
        };
        // `(1)` 항 표지를 제목 괄호로 삼키면 본문에서 사라지고 뒤의
        // `제M조…` 본문이 인용으로 오판된다. 표지 앞까지만 조 머리로 본다.
        let head_end = match trty_para_marker_head_len(m.as_str()) {
            Some(marker_pos) => m.start() + marker_pos,
            None => m.end() + trty_title_tail_len(m.as_str(), &body[m.end()..]),
        };
        let section_reset = heads.last().is_some_and(|&(_, prev_end, _, _, _)| {
            find_trty_section_marker(&body[prev_end..m.start()]).is_some()
        });
        let untitled_context = (prev_untitled || heads.is_empty()) && !section_reset;
        if !is_trty_article_head(
            &body[m.start()..head_end],
            &body[head_end..],
            expected_next,
            untitled_context,
        ) {
            continue;
        }
        // 이 조가 무제목인가: 괄호 제목이 없고 첫 비어 있지 않은 줄이
        // 표제형이 아닌 문장·항 표지이면 무제목으로 본다.
        let candidate_untitled = {
            let head = &body[m.start()..head_end];
            if head.contains(['(', '[', '（', '〈']) {
                false
            } else {
                match body[head_end..]
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                {
                    None => true,
                    Some(line) => {
                        line.starts_with(['(', '（'])
                            || is_trty_sentence_line(line)
                            || !is_trty_heading(line)
                    }
                }
            }
        };
        let raw_code = main_n * 1000 + sub_n;
        let mut prev_cut: Option<usize> = None;
        if let Some(&(_, prev_end, _, _, _)) = heads.last() {
            let gap = &body[prev_end..m.start()];
            if let Some(rel) = find_trty_section_marker(gap) {
                section_idx += 1;
                prev_cut = Some(prev_end + rel);
            } else if raw_code <= prev_raw_code {
                continue;
            }
        }
        prev_raw_code = raw_code;
        let code = section_idx * 1_000_000 + raw_code;
        if let Some(cut) = prev_cut {
            if let Some(last) = heads.last_mut() {
                last.4 = Some(cut);
            }
        }
        heads.push((m.start(), head_end, code, section_idx, None));
        prev_untitled = candidate_untitled;
    }
    if heads.is_empty() {
        return (vec![], false);
    }
    let mut arts = Vec::new();
    let mut mains: Vec<i64> = Vec::new();
    for i in 0..heads.len() {
        let (_, start, code, sec, cut_end) = heads[i];
        if sec == 0 && code % 1000 == 0 {
            mains.push(code / 1000);
        }
        let next_start = if i + 1 < heads.len() { heads[i + 1].0 } else { body.len() };
        let end = cut_end.map(|c| c.min(next_start)).unwrap_or(next_start);
        let chunk = body[start..end].trim();
        let mut paras = Vec::new();
        let p_matches: Vec<_> = r.trty_para.captures_iter(chunk).collect();
        if p_matches.is_empty() {
            let mut lines = chunk.lines().map(str::trim).filter(|l| !l.is_empty());
            let first = lines.next().unwrap_or("");
            let rest_str = lines.collect::<Vec<_>>().join("\n");
            let (title, body_part) = if !rest_str.is_empty() && is_trty_heading(first) {
                (first.to_string(), rest_str)
            } else if rest_str.is_empty() && is_trty_heading(first) {
                (first.to_string(), String::new())
            } else {
                (String::new(), chunk.to_string())
            };
            let it_matches: Vec<_> = r.trty_item.captures_iter(&body_part).collect();
            let (art_text, art_paras) = if it_matches.is_empty() {
                (body_part.split_whitespace().collect::<Vec<_>>().join(" "), vec![])
            } else {
                let (head, its) = parse_trty_items(&body_part, &it_matches, r);
                (String::new(), vec![Para { no: Int::Small(1), text: head, items: its, deleted: false }])
            };
            arts.push(Art {
                code: Int::Small(code),
                title,
                text: art_text,
                deleted: false,
                paras: art_paras,
                effective: Some(String::new()),
                note_date: None,
                note_detc: vec![],
                fine_text: None,
                no_sem: false,
                no_sem_paras: false,
                own_name: None,
            });
        } else {
            let lead = chunk[..p_matches[0].get(0).unwrap().start()]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let (art_title, art_text) = if is_trty_heading(&lead) {
                (lead, String::new())
            } else {
                (String::new(), lead)
            };
            for j in 0..p_matches.len() {
                let pc = &p_matches[j];
                let pm = pc.get(0).unwrap();
                let pno: i64 = pc[1].parse().unwrap_or((j + 1) as i64);
                let p_end = if j + 1 < p_matches.len() {
                    p_matches[j + 1].get(0).unwrap().start()
                } else {
                    chunk.len()
                };
                let pchunk = chunk[pm.end()..p_end].trim();
                let it_matches: Vec<_> = r.trty_item.captures_iter(pchunk).collect();
                let (ptext, items) = if it_matches.is_empty() {
                    (pchunk.split_whitespace().collect::<Vec<_>>().join(" "), vec![])
                } else {
                    parse_trty_items(pchunk, &it_matches, r)
                };
                paras.push(Para {
                    no: Int::Small(pno),
                    text: ptext,
                    items,
                    deleted: false,
                });
            }
            arts.push(Art {
                code: Int::Small(code),
                title: art_title,
                text: art_text,
                deleted: false,
                paras,
                effective: Some(String::new()),
                note_date: None,
                note_detc: vec![],
                fine_text: None,
                no_sem: false,
                no_sem_paras: false,
                own_name: None,
            });
        }
    }
    let contiguous = mains.len() >= 3
        && mains.iter().enumerate().all(|(i, &m)| m == (i as i64) + 1);
    (arts, contiguous)
}

fn parse_trty(root: Node, path: &str, sha: String) -> Option<Law> {
    let tid = {
        let a = first_tag_text(root, "조약일련번호");
        if a.is_empty() { first_tag_text(root, "조약ID") } else { a }
    };
    if tid.is_empty() {
        return None;
    }
    let name = first_tag_text(root, "조약명_한글");
    let no = first_tag_text(root, "조약번호");
    let eff = doc_date(&first_tag_text(root, "발효일자"));
    let rat_raw = first_tag_text(root, "국회비준동의여부").to_ascii_uppercase();
    let ratified = if rat_raw == "Y" || rat_raw == "N" { rat_raw } else { String::new() };
    let content = tag_text_joined(root, "조약내용");
    let (parsed_arts, contiguous) = parse_trty_articles(&content);
    let arts = if contiguous { parsed_arts } else { vec![] };

    let mut st: BTreeMap<String, i64> = BTreeMap::new();
    if !contiguous {
        st.insert("noArticles".to_string(), 1);
    }
    let rat_key = if ratified.is_empty() { "unknown" } else { ratified.as_str() };
    st.insert(format!("ratified:{rat_key}"), 1);

    // 조약은 부속서 체계를 쓰므로 한국 법령식 별표·별지 인용 검사 대상이 아니다.
    // annex_known=false 유지가 의도된 계약이다 (적대 리뷰 NB-2).
    let mut law = base_doc_law(path, sha, "trty");
    law.id = format!("TRTY{tid}");
    law.name = if name.is_empty() { format!("조약 {no}") } else { name };
    law.kind = "조약".to_string();
    law.effective = eff.clone();
    law.articles = arts;
    law.doc_date = Some(eff);
    law.old_version = Some(false);
    law.level = Some(1);
    law.fam = Some(format!("조약{tid}"));
    law.ratified = Some(ratified);
    law.doc_stats = Some(st);
    Some(law)
}

fn vocabulary(texts: &[String]) -> HashMap<String, usize> {
    let r = rx();
    let mut out = HashMap::new();
    for t in texts {
        for line in t.split('\n') {
            let ws: Vec<&str> = r.word.find_iter(line).map(|m| m.as_str()).collect();
            if ws.len() >= 3 {
                for &w in &ws[1..ws.len() - 1] {
                    *out.entry(w.to_string()).or_insert(0) += 1;
                }
            }
        }
    }
    out
}

fn join_wrapped(lines: &[&str], vocab: &HashMap<String, usize>) -> String {
    let r = rx();
    let mut out = lines[0].trim().to_string();
    for &ln in &lines[1..] {
        let ln = ln.trim();
        let glue = match (r.word_end.find(&out), r.word_start.find(ln)) {
            (Some(a), Some(b)) => {
                let mut joined = String::with_capacity(a.as_str().len() + b.as_str().len());
                joined.push_str(a.as_str());
                joined.push_str(b.as_str());
                vocab.contains_key(&joined)
            }
            _ => false,
        };
        if !glue {
            out.push(' ');
        }
        out.push_str(ln);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn annex_blocks(text: &str, vocab: &HashMap<String, usize>, st: &mut BTreeMap<String, i64>) -> Vec<String> {
    let r = rx();
    let mut cur: Vec<&str> = Vec::new();
    let mut out = Vec::new();
    let flush = |cur: &mut Vec<&str>, out: &mut Vec<String>, st: &mut BTreeMap<String, i64>| {
        if !cur.is_empty() {
            let joined = join_wrapped(cur, vocab);
            let unmark = r.mark.replace(&joined, "");
            let fixed = r.split_branch.replace_all(&unmark, "$1$2");
            if r.sent.is_match(&fixed) {
                out.push(fixed.into_owned());
            } else {
                *st.entry("notSentence".to_string()).or_insert(0) += 1;
            }
            cur.clear();
        }
    };
    for line in text.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        if r.table.is_match(line) {
            flush(&mut cur, &mut out, st);
            *st.entry("tableLines".to_string()).or_insert(0) += 1;
            continue;
        }
        if r.block.is_match(line) {
            flush(&mut cur, &mut out, st);
        }
        cur.push(line);
        if r.sent_end.is_match(line) {
            flush(&mut cur, &mut out, st);
        }
    }
    flush(&mut cur, &mut out, st);
    out
}

fn parse_annex(doc: &str, root: Node, path: &str, sha: String) -> Option<Law> {
    if (doc == "admbyl" && root.tag_name().name() == "admRulBylSearch")
        || (matches!(doc, "ordinbyl" | "licbyl") && root.tag_name().name() == "licBylSearch")
    {
        return parse_list_catalog(doc, root, path, sha);
    }
    let (lid, name, kind, eff, org, prefix, forced_level) = match doc {
        "admbyl" => {
            let id = {
                let a = first_tag_text(root, "행정규칙ID");
                if a.is_empty() { first_tag_text(root, "행정규칙일련번호") } else { a }
            };
            let nm = first_tag_text(root, "행정규칙명");
            let kd = first_tag_text(root, "행정규칙종류");
            let ef = {
                let a = first_tag_text(root, "시행일자");
                if a.is_empty() { first_tag_text(root, "발령일자") } else { a }
            };
            let og = first_tag_text(root, "소관부처명");
            (id, nm, kd, doc_date(&ef), og, "ADMBYL", Some(4))
        }
        "ordinbyl" => {
            let id = {
                let a = first_tag_text(root, "자치법규ID");
                if a.is_empty() { first_tag_text(root, "자치법규일련번호") } else { a }
            };
            let nm = first_tag_text(root, "자치법규명");
            let kd = first_tag_text(root, "자치법규종류");
            let ef = first_tag_text(root, "시행일자");
            let og = first_tag_text(root, "지자체기관명");
            (id, nm, kd, doc_date(&ef), og, "ORDINBYL", None)
        }
        _ => {
            let id = first_tag_text(root, "법령ID");
            let nm = first_tag_text(root, "법령명_한글");
            let kd = first_tag_text(root, "법종구분");
            let ef = doc_date(&first_tag_text(root, "시행일자"));
            (id, nm, kd, ef, String::new(), "BYL", None)
        }
    };
    if lid.is_empty() || name.is_empty() {
        return None;
    }
    let units: Vec<Node> = root
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "별표단위")
        .collect();
    if units.is_empty() {
        return None;
    }
    let mut texts: Vec<String> = units.iter().map(|&u| child_text(u, "별표내용")).collect();
    let mut vocab_src = texts.clone();
    for tag in ["조문내용", "항내용", "호내용", "목내용"] {
        for n in root.descendants() {
            if n.is_element() && n.tag_name().name() == tag {
                if let Some(t) = n.text() {
                    if !t.is_empty() {
                        vocab_src.push(t.to_string());
                    }
                }
            }
        }
    }
    let vocab = vocabulary(&vocab_src);
    let mut arts = Vec::new();
    let mut st: BTreeMap<String, i64> = BTreeMap::new();
    let mut used_codes: BTreeSet<i64> = BTreeSet::new();
    let mut annexes: Vec<Annex> = Vec::new();
    let mut annex_unsure = false;
    for (idx, (u, t)) in units.into_iter().zip(texts.drain(..)).enumerate() {
        let sec = match child_text(u, "별표구분").as_str() {
            "별표" => "별표",
            "서식" | "별지" => "서식",
            _ => "부록",
        };
        *st.entry(sec.to_string()).or_insert(0) += 1;
        let bs = annex_blocks(&t, &vocab, &mut st);
        let bno = child_text(u, "별표번호");
        let bsub = child_text(u, "별표가지번호");
        let mut num = artnum(if bno.is_empty() { "0" } else { &bno }, &bsub)
            .ok()
            .and_then(|v| match v {
                Int::Small(x) => Some(x),
                Int::Big(_) => None,
            })
            .unwrap_or(0);
        let base_code = sec_code(sec) * SEC;
        if !used_codes.insert(base_code + num) {
            num = (idx as i64 + 1) * 1000 + (num % 1000);
            while !used_codes.insert(base_code + num) {
                num += 1;
            }
        }
        let title = child_text(u, "별표제목");
        // 별표 문서 자체가 별표 목록이다. 목록을 싣지 않고 known=false 로 두면
        // 본문 별표 인용 검사가 통째로 빠진다. 구분·번호를 확정 못 한 단위는
        // unsure 로 전달해 없는 별표 A등급 단정을 막는다 (#15).
        let annex_kind = match sec {
            "별표" => 1,
            "서식" => 2,
            _ => 0,
        };
        if doc == "ordinbyl" {
            // 자치법규는 제목이 종류·번호·범위의 정본이다. 구분 칸(서식)과
            // 일련번호만 믿으면 [별표 1]이 서식 1이 돼 거짓 A등급이 된다.
            let parsed_title = parse_annex_title(&title);
            if !parsed_title.is_empty() {
                for (idx, (pkd, pcode)) in parsed_title.into_iter().enumerate() {
                    annexes.push(Annex {
                        kind: pkd,
                        code: pcode,
                        title: if idx == 0 { title.clone() } else { String::new() },
                        text: String::new(),
                    });
                }
            } else {
                annex_unsure = true;
                if annex_kind != 0 && annex_number_valid(&bno, &bsub) {
                    if let Ok(code) = artnum(&bno, &bsub) {
                        annexes.push(Annex {
                            kind: annex_kind,
                            code,
                            title: title.clone(),
                            text: String::new(),
                        });
                    }
                }
            }
        } else if annex_kind == 0
            || !annex_number_valid(&bno, &bsub)
            || (annex_number_is_zero(&bno) && !parse_annex_title(&title).is_empty())
        {
            annex_unsure = true;
        } else if let Ok(code) = artnum(&bno, &bsub) {
            annexes.push(Annex { kind: annex_kind, code, title: title.clone(), text: String::new() });
        } else {
            annex_unsure = true;
        }
        arts.push(make_section(sec, bs, num, title, true));
    }

    let lv = forced_level.unwrap_or_else(|| level_of(&kind, &name));
    let mut law = base_doc_law(path, sha, doc);
    law.id = format!("{prefix}{lid}");
    law.name = format!("{name} 별표·서식");
    law.kind = kind;
    law.effective = eff.clone();
    let mut fk = family_key(&name);
    if !org.is_empty() {
        fk = format!("{fk}@{org}");
    }
    law.org = org;
    law.articles = arts;
    law.annex_known = true;
    law.annex_unsure = annex_unsure;
    law.annexes = annexes;
    law.doc_date = Some(eff);
    law.old_version = Some(false);
    law.own_name = Some(name.clone());
    law.level = Some(lv);
    law.fam = Some(fk);
    law.doc_stats = Some(st);
    Some(law)
}

fn file_stem_str(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".to_string())
}

fn first_child_tag_text(parent: Node, tags: &[&str]) -> String {
    for &t in tags {
        let v = child_text(parent, t);
        if !v.is_empty() {
            return v;
        }
    }
    String::new()
}

fn parse_statute_doc(doc: &str, path: &str) -> Result<(Option<Law>, crate::Repairs), crate::ParseFailure> {
    let parsed = crate::parse_law_xml_report(path, false, None, false)?;
    let repairs = parsed.repairs;
    let mut law = parsed.law;
    if law.id.is_empty() {
        return Ok((None, repairs));
    }
    let stem = file_stem_str(path);
    let prefix = doc.to_ascii_uppercase();
    if doc == "eflaw_history" {
        law.id = format!("{prefix}_{stem}");
    } else if matches!(doc, "eflaw_upcoming" | "eflaw_current")
        && !stem.is_empty()
        && stem != law.id
    {
        let orig = law.id.clone();
        law.id = format!("{prefix}_{orig}_{stem}");
    } else {
        let orig = law.id.clone();
        law.id = format!("{prefix}_{orig}");
    }
    let dt = doc_date(&law.effective);
    let lv = level_of(&law.kind, &law.name);
    let mut fk = family_key(&law.name);
    if !law.org.is_empty() {
        fk = format!("{fk}@{}", law.org);
    }
    let mut st = BTreeMap::new();
    st.insert("articles".to_string(), law.articles.len() as i64);
    law.doc = Some(doc.to_string());
    law.doc_date = Some(dt);
    law.old_version = Some(doc == "eflaw_history");
    law.level = Some(lv);
    law.fam = Some(fk);
    law.doc_stats = Some(st);
    Ok((Some(law), repairs))
}

fn parse_elaw(root: Node, path: &str, sha: String) -> Option<Law> {
    let inf = root
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "InfSection")?;
    let ls_id = child_text(inf, "lsId");
    if ls_id.is_empty() {
        return None;
    }
    let name = {
        let a = child_text(inf, "lsNmEng");
        if a.is_empty() { format!("elaw {ls_id}") } else { a }
    };
    let eff = doc_date(&child_text(inf, "ancYd"));
    let mut arts = Vec::new();
    let mut used_codes: BTreeSet<i64> = BTreeSet::new();
    if let Some(jo_sec) = root
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "JoSection")
    {
        for (idx, jo) in jo_sec
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "Jo")
            .enumerate()
        {
            let jno = child_text(jo, "joNo");
            let jbr = child_text(jo, "joBrNo");
            let mut code = artnum(&jno, &jbr)
                .ok()
                .and_then(|v| match v {
                    Int::Small(x) => Some(x),
                    Int::Big(_) => None,
                })
                .unwrap_or(0);
            if code <= 0 || !used_codes.insert(code) {
                code = (idx as i64 + 1) * 1000;
                while !used_codes.insert(code) {
                    code += 1;
                }
            }
            let title = child_text(jo, "joTtl");
            let cts = plain(&child_text(jo, "joCts"))
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            arts.push(Art {
                code: Int::Small(code),
                title,
                text: cts,
                deleted: false,
                paras: vec![],
                effective: Some(eff.clone()),
                note_date: None,
                note_detc: vec![],
                fine_text: None,
                no_sem: true,
                no_sem_paras: false,
                own_name: None,
            });
        }
    }
    let addenda_cnt = root
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "ArSection")
        .map(|s| s.children().filter(|n| n.is_element()).count() as i64)
        .unwrap_or(0);
    let annexes_cnt = root
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "BylSection")
        .map(|s| s.children().filter(|n| n.is_element()).count() as i64)
        .unwrap_or(0);
    let mut st = BTreeMap::new();
    st.insert("articles".to_string(), arts.len() as i64);
    st.insert("addenda".to_string(), addenda_cnt);
    st.insert("annexes".to_string(), annexes_cnt);

    let mut law = base_doc_law(path, sha, "elaw");
    law.id = format!("ELAW{ls_id}");
    law.name = name;
    law.kind = "영문법령".to_string();
    law.effective = eff.clone();
    law.articles = arts;
    law.doc_date = Some(eff);
    law.old_version = Some(false);
    law.level = Some(1);
    law.fam = Some(format!("elaw{ls_id}"));
    law.doc_stats = Some(st);
    Some(law)
}

fn push_rel_art(arts: &mut Vec<Art>, sec_name: &str, num: &mut i64, title: String, lines: Vec<String>) {
    push_rel_art_own(arts, sec_name, num, title, lines, None);
}

fn push_rel_art_own(
    arts: &mut Vec<Art>,
    sec_name: &str,
    num: &mut i64,
    title: String,
    lines: Vec<String>,
    own_name: Option<String>,
) {
    *num += 1;
    let body: Vec<String> = lines
        .into_iter()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect();
    let mut art = make_section(sec_name, body, *num, title, true);
    art.own_name = own_name.filter(|s| !s.is_empty());
    arts.push(art);
}

fn parse_relation(kind: &str, root: Node, path: &str, sha: String) -> Option<Law> {
    let stem = file_stem_str(path);
    let mut arts = Vec::new();
    let mut st = BTreeMap::new();
    let mut fam_names: BTreeSet<String> = BTreeSet::new();
    let mut num = 0i64;
    let mut doc_own_name: Option<String> = None;
    let (raw_id, name, law_kind, eff) = match kind {
        "oldAndNew" | "admrulOldAndNew" => {
            let new_info = root
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "신조문_기본정보");
            let old_info = root
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "구조문_기본정보");
            let info = new_info.or(old_info);
            let id = info
                .map(|n| first_child_tag_text(n, &["법령ID", "행정규칙ID", "법령일련번호", "행정규칙일련번호"]))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| stem.clone());
            let raw_nm = info
                .map(|n| first_child_tag_text(n, &["법령명", "행정규칙명"]))
                .filter(|s| !s.is_empty());
            if let Some(ref on) = raw_nm {
                doc_own_name = Some(on.clone());
            }
            let nm = raw_nm.unwrap_or_else(|| format!("{} {}", kind_name(kind), stem));
            let kd = info
                .map(|n| first_child_tag_text(n, &["법종구분", "행정규칙종류"]))
                .unwrap_or_default();
            let ef = doc_date(
                &info
                    .map(|n| first_child_tag_text(n, &["시행일자", "발령일자", "공포일자"]))
                    .unwrap_or_default(),
            );
            if !nm.is_empty() {
                fam_names.insert(nm.clone());
            }
            let mut old_n = 0i64;
            if let Some(ol) = root
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "구조문목록")
            {
                for jo in ol.children().filter(|n| n.is_element() && n.tag_name().name() == "조문") {
                    if let Some(t) = jo.text() {
                        let c = plain(t);
                        if !c.trim().is_empty() {
                            old_n += 1;
                            push_rel_art(&mut arts, "구조문", &mut num, String::new(), vec![c]);
                        }
                    }
                }
            }
            let mut new_n = 0i64;
            if let Some(nl) = root
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "신조문목록")
            {
                for jo in nl.children().filter(|n| n.is_element() && n.tag_name().name() == "조문") {
                    if let Some(t) = jo.text() {
                        let c = plain(t);
                        if !c.trim().is_empty() {
                            new_n += 1;
                            push_rel_art(&mut arts, "신조문", &mut num, String::new(), vec![c]);
                        }
                    }
                }
            }
            st.insert("old_articles".to_string(), old_n);
            st.insert("new_articles".to_string(), new_n);
            (id, format!("{nm} {}", kind_name(kind)), kd, ef)
        }
        "thdCmp_cite" | "thdCmp_deleg" => {
            let info = root
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "기본정보");
            let id = info
                .map(|n| first_child_tag_text(n, &["법령ID", "법령일련번호"]))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| stem.clone());
            let raw_nm = info
                .map(|n| first_child_tag_text(n, &["법령명"]))
                .filter(|s| !s.is_empty());
            let base_law_nm = info
                .map(|n| first_child_tag_text(n, &["기준법령명", "법령명"]))
                .filter(|s| !s.is_empty());
            let decree_nm = info
                .map(|n| first_child_tag_text(n, &["시행령명"]))
                .filter(|s| !s.is_empty());
            let rule_nm = info
                .map(|n| first_child_tag_text(n, &["시행규칙명"]))
                .filter(|s| !s.is_empty());
            doc_own_name = raw_nm.clone().or_else(|| base_law_nm.clone());
            let nm = raw_nm.unwrap_or_else(|| format!("{} {}", kind_name(kind), stem));
            let kd = info
                .map(|n| first_child_tag_text(n, &["법종구분"]))
                .unwrap_or_default();
            let ef = doc_date(
                &info
                    .map(|n| first_child_tag_text(n, &["시행일자", "공포일자"]))
                    .unwrap_or_default(),
            );
            for t in ["법령명", "시행령명", "시행규칙명", "기준법령명"] {
                let v = tag_text_joined(root, t);
                for ln in v.lines() {
                    let s = ln.trim();
                    if !s.is_empty() {
                        fam_names.insert(s.to_string());
                    }
                }
            }
            let box_tag = if kind == "thdCmp_cite" {
                "인용조문삼단비교"
            } else {
                "위임조문삼단비교"
            };
            let mut cnt = 0i64;
            if let Some(bx) = root
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == box_tag)
            {
                let mut seen_typed = false;
                for item in bx.descendants().filter(|n| n.is_element()) {
                    let own = match item.tag_name().name() {
                        "법률조문" => base_law_nm.clone().or_else(|| doc_own_name.clone()),
                        "시행령조문" => decree_nm.clone().or_else(|| doc_own_name.clone()),
                        "시행규칙조문" => rule_nm.clone().or_else(|| doc_own_name.clone()),
                        _ => continue,
                    };
                    seen_typed = true;
                    let jno = child_text(item, "조번호");
                    let jttl = child_text(item, "조제목");
                    let jcts = plain(&child_text(item, "조내용"));
                    if !jcts.trim().is_empty() {
                        cnt += 1;
                        let title = if !jttl.is_empty() { jttl } else { jno };
                        push_rel_art_own(&mut arts, "삼단비교", &mut num, title, vec![jcts], own);
                    }
                }
                if !seen_typed {
                    for item in bx.children().filter(|n| n.is_element()) {
                        let jno = child_text(item, "조번호");
                        let jttl = child_text(item, "조제목");
                        let jcts = plain(&child_text(item, "조내용"));
                        if !jcts.trim().is_empty() {
                            cnt += 1;
                            let title = if !jttl.is_empty() { jttl } else { jno };
                            push_rel_art_own(
                                &mut arts,
                                "삼단비교",
                                &mut num,
                                title,
                                vec![jcts],
                                doc_own_name.clone(),
                            );
                        }
                    }
                }
            }
            st.insert("articles".to_string(), cnt);
            (id, format!("{nm} {}", kind_name(kind)), kd, ef)
        }
        "lsDelegated" => {
            let info = root.descendants().find(|n| n.is_element() && n.tag_name().name() == "법령정보");
            let id = info
                .map(|n| first_child_tag_text(n, &["법령ID", "법령일련번호"]))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| stem.clone());
            let raw_nm = info
                .map(|n| first_child_tag_text(n, &["법령명"]))
                .filter(|s| !s.is_empty());
            if let Some(ref on) = raw_nm {
                doc_own_name = Some(on.clone());
            }
            let nm = raw_nm.unwrap_or_else(|| format!("{} {}", kind_name(kind), stem));
            let ef = doc_date(
                &info
                    .map(|n| first_child_tag_text(n, &["시행일자", "공포일자"]))
                    .unwrap_or_default(),
            );
            if !nm.is_empty() {
                fam_names.insert(nm.clone());
            }
            let mut cnt = 0i64;
            for w in root
                .descendants()
                .filter(|n| n.is_element() && n.tag_name().name() == "위임조문정보")
            {
                let jno = first_tag_text(w, "조문번호");
                let jttl = first_tag_text(w, "조문제목");
                let mut lines = Vec::new();
                for wi in w.children().filter(|n| n.is_element() && n.tag_name().name() == "위임정보") {
                    let gubun = child_text(wi, "위임구분");
                    let target = first_child_tag_text(
                        wi,
                        &["위임법령제목", "위임자치법규제목", "위임행정규칙제목"],
                    );
                    if !target.is_empty() {
                        fam_names.insert(target.clone());
                    }
                    let line_txt = first_tag_text(wi, "라인텍스트");
                    let jhm = first_tag_text(wi, "조항호목");
                    let desc = [gubun, target, jhm, line_txt]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !desc.is_empty() {
                        cnt += 1;
                        lines.push(desc);
                    }
                }
                if !lines.is_empty() {
                    let title = if !jttl.is_empty() { jttl } else { format!("제{jno}조") };
                    push_rel_art(&mut arts, "위임정보", &mut num, title, lines);
                }
            }
            st.insert("delegation_links".to_string(), cnt);
            (id, format!("{nm} 위임법령"), String::new(), ef)
        }
        "lsRlt" => {
            let id = {
                let a = first_tag_text(root, "기준법령ID");
                if a.is_empty() { stem.clone() } else { a }
            };
            let nm = {
                let a = first_tag_text(root, "기준법령명");
                if a.is_empty() { format!("{} {}", kind_name(kind), stem) } else { a }
            };
            if !nm.is_empty() {
                fam_names.insert(nm.clone());
            }
            let mut cnt = 0i64;
            for rlt in root
                .descendants()
                .filter(|n| n.is_element() && n.tag_name().name() == "관련법령")
            {
                let rname = child_text(rlt, "관련법령명");
                let rrel = child_text(rlt, "법령간관계");
                let rid = child_text(rlt, "관련법령ID");
                if !rname.is_empty() {
                    fam_names.insert(rname.clone());
                    cnt += 1;
                    let line = format!("{rrel}: {rname} ({rid})");
                    push_rel_art(&mut arts, "관련법령", &mut num, rname, vec![line]);
                }
            }
            st.insert("related_laws".to_string(), cnt);
            (id, format!("{nm} 관련법령"), String::new(), String::new())
        }
        "lsStmd" => {
            let info = root
                .children()
                .find(|n| n.is_element() && n.tag_name().name() == "기본정보");
            let id = info
                .map(|n| first_child_tag_text(n, &["법령ID", "법령일련번호"]))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| stem.clone());
            let nm = info
                .map(|n| first_child_tag_text(n, &["법령명"]))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{} {}", kind_name(kind), stem));
            let kd = info
                .map(|n| first_child_tag_text(n, &["법종구분"]))
                .unwrap_or_default();
            let ef = doc_date(
                &info
                    .map(|n| first_child_tag_text(n, &["시행일자", "공포일자"]))
                    .unwrap_or_default(),
            );
            let mut cnt = 0i64;
            for sec in ["상하위법", "관련법령"] {
                if let Some(bx) = root.children().find(|n| n.is_element() && n.tag_name().name() == sec) {
                    for sub in bx.descendants().filter(|n| n.is_element() && n.tag_name().name() == "기본정보") {
                        let snm = first_child_tag_text(sub, &["법령명", "자치법규명", "행정규칙명"]);
                        let skd = first_child_tag_text(sub, &["법종구분", "자치법규종류", "행정규칙종류"]);
                        let sid = first_child_tag_text(sub, &["법령ID", "자치법규ID", "행정규칙ID"]);
                        if !snm.is_empty() {
                            fam_names.insert(snm.clone());
                            cnt += 1;
                            let line = format!("{skd} {snm} ({sid})");
                            push_rel_art(&mut arts, "체계도", &mut num, snm, vec![line]);
                        }
                    }
                }
            }
            st.insert("hierarchy_nodes".to_string(), cnt);
            (id, format!("{nm} 체계도"), kd, ef)
        }
        _ => return None,
    };

    let fams: Vec<String> = fam_names
        .into_iter()
        .map(|n| family_key(&n))
        .filter(|k| !k.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let lv = if law_kind.is_empty() { 4 } else { level_of(&law_kind, &name) };
    let mut law = base_doc_law(path, sha, kind);
    law.id = format!("{}_{}", kind.to_ascii_uppercase(), raw_id);
    law.name = name;
    law.kind = if law_kind.is_empty() { kind_name(kind).to_string() } else { law_kind };
    law.effective = eff.clone();
    law.articles = arts;
    law.doc_date = Some(eff);
    law.old_version = Some(false);
    law.own_name = doc_own_name;
    law.level = Some(lv);
    law.fams = Some(fams);
    law.doc_stats = Some(st);
    Some(law)
}

fn parse_term(kind: &str, root: Node, path: &str, sha: String) -> Option<Law> {
    let stem = file_stem_str(path);
    let mut arts = Vec::new();
    let mut st = BTreeMap::new();
    let mut fam_names: BTreeSet<String> = BTreeSet::new();
    let mut num = 0i64;
    let mut title_name = String::new();

    match kind {
        "lstrm" => {
            let mut cur_id = String::new();
            let mut cur_name = String::new();
            let mut cur_src = String::new();
            let mut cur_def = String::new();
            let flush = |arts: &mut Vec<Art>,
                         num: &mut i64,
                         fam_names: &mut BTreeSet<String>,
                         title_name: &mut String,
                         id: &str,
                         nm: &str,
                         src: &str,
                         def: &str| {
                if id.is_empty() && nm.is_empty() && def.is_empty() {
                    return;
                }
                if title_name.is_empty() && !nm.is_empty() {
                    *title_name = nm.to_string();
                }
                let own = if !src.is_empty() {
                    let base_src = src.split('[').next().unwrap_or("").trim();
                    if !base_src.is_empty() {
                        fam_names.insert(base_src.to_string());
                        Some(base_src.to_string())
                    } else {
                        None
                    }
                } else {
                    None
                };
                let clean_def = plain_style(&plain(def));
                let mut lines = Vec::new();
                if !clean_def.trim().is_empty() {
                    lines.push(clean_def);
                } else if !src.trim().is_empty() {
                    lines.push(src.trim().to_string());
                }
                push_rel_art_own(arts, "용어정의", num, nm.to_string(), lines, own);
            };
            for ch in root.children().filter(|n| n.is_element()) {
                let tag = ch.tag_name().name();
                let txt = ch.text().map(strip).unwrap_or("").to_string();
                if tag == "법령용어일련번호" {
                    flush(
                        &mut arts,
                        &mut num,
                        &mut fam_names,
                        &mut title_name,
                        &cur_id,
                        &cur_name,
                        &cur_src,
                        &cur_def,
                    );
                    cur_id = txt;
                    cur_name.clear();
                    cur_src.clear();
                    cur_def.clear();
                } else if tag == "법령용어명_한글" {
                    cur_name = txt;
                } else if tag == "출처" {
                    cur_src = txt;
                } else if tag == "법령용어정의" {
                    cur_def = txt;
                }
            }
            flush(
                &mut arts,
                &mut num,
                &mut fam_names,
                &mut title_name,
                &cur_id,
                &cur_name,
                &cur_src,
                &cur_def,
            );
            st.insert("definitions".to_string(), num);
        }
        "lstrmRlt" | "dlytrmRlt" => {
            let main_tag = if kind == "lstrmRlt" { "법령용어" } else { "일상용어" };
            let name_tag = if kind == "lstrmRlt" { "법령용어명" } else { "일상용어명" };
            let rel_name_tag = if kind == "lstrmRlt" { "일상용어명" } else { "법령용어명" };
            let mut cnt = 0i64;
            for item in root.children().filter(|n| n.is_element() && n.tag_name().name() == main_tag) {
                let nm = child_text(item, name_tag);
                if title_name.is_empty() && !nm.is_empty() {
                    title_name = nm.clone();
                }
                let mut lines = Vec::new();
                for rlt in item.children().filter(|n| n.is_element() && n.tag_name().name() == "연계용어") {
                    let rn = child_text(rlt, rel_name_tag);
                    let rr = child_text(rlt, "용어관계");
                    if !rn.is_empty() {
                        cnt += 1;
                        lines.push(if rr.is_empty() { rn } else { format!("{rr}: {rn}") });
                    }
                }
                if !lines.is_empty() || !nm.is_empty() {
                    push_rel_art(&mut arts, "용어연계", &mut num, nm, lines);
                }
            }
            st.insert("relations".to_string(), cnt);
        }
        "lstrmRltJo" => {
            let mut cnt = 0i64;
            for item in root.children().filter(|n| n.is_element() && n.tag_name().name() == "법령용어") {
                let nm = child_text(item, "법령용어명");
                if title_name.is_empty() && !nm.is_empty() {
                    title_name = nm.clone();
                }
                for lf in item.children().filter(|n| n.is_element() && n.tag_name().name() == "연계법령") {
                    let lnm = child_text(lf, "법령명");
                    let jno = child_text(lf, "조번호");
                    let jbr = child_text(lf, "조가지번호");
                    let jcts = plain(&child_text(lf, "조문내용"));
                    if !lnm.is_empty() {
                        fam_names.insert(lnm.clone());
                    }
                    cnt += 1;
                    let ttl = format!("{lnm} 제{jno}조{}", if jbr != "00" && !jbr.is_empty() { format!("의{jbr}") } else { String::new() });
                    let lines = if jcts.trim().is_empty() { vec![ttl.clone()] } else { vec![jcts] };
                    let own = (!lnm.is_empty()).then_some(lnm);
                    push_rel_art_own(&mut arts, "용어연계", &mut num, ttl, lines, own);
                }
            }
            st.insert("linked_articles".to_string(), cnt);
        }
        _ => return None,
    }

    if arts.is_empty() {
        return None;
    }
    let fams: Vec<String> = fam_names
        .into_iter()
        .map(|n| family_key(&n))
        .filter(|k| !k.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut law = base_doc_law(path, sha, kind);
    law.id = format!("{}_{}", kind.to_ascii_uppercase(), stem);
    law.name = if title_name.is_empty() {
        format!("{} {stem}", kind_name(kind))
    } else {
        format!("{} {title_name}", kind_name(kind))
    };
    law.kind = kind_name(kind).to_string();
    law.articles = arts;
    law.doc_date = Some(String::new());
    law.old_version = Some(false);
    law.level = Some(CASE_LEVEL);
    law.fams = Some(fams);
    law.doc_stats = Some(st);
    Some(law)
}

fn is_search_list_root(kind: &str, root: Node) -> bool {
    let rname = root.tag_name().name();
    if rname.ends_with("Search") || (kind.ends_with("CgmExpc") && rname == "CgmExpc") {
        return true;
    }
    let has_total = root
        .children()
        .any(|n| n.is_element() && matches!(n.tag_name().name(), "totalCnt" | "검색결과개수"));
    let has_page = root
        .children()
        .any(|n| n.is_element() && n.tag_name().name() == "page");
    has_total && has_page
}

fn parse_list_catalog(kind: &str, root: Node, path: &str, sha: String) -> Option<Law> {
    let stem = file_stem_str(path);
    let item_tag = match kind {
        "oneview" => "item",
        "lstrmAI" => "법령용어",
        "dlytrm" => "일상용어",
        "admbyl" => "admrulbyl",
        "ordinbyl" => "ordinbyl",
        "licbyl" => "licbyl",
        k if k.ends_with("CgmExpc") => "cgmExpc",
        _ => "law",
    };
    let mut items: Vec<Node> = root
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == item_tag)
        .collect();
    if items.is_empty() {
        // 40여 종 보조 문서(list/*.xml)의 일반 반복 레코드 노드 자동 탐지 (#537)
        items = root
            .children()
            .filter(|n| {
                n.is_element()
                    && !matches!(
                        n.tag_name().name(),
                        "target"
                            | "키워드"
                            | "section"
                            | "totalCnt"
                            | "검색결과개수"
                            | "page"
                            | "numOfRows"
                            | "resultCode"
                            | "resultMsg"
                    )
                    && n.children().any(|c| c.is_element())
            })
            .collect();
    }
    if items.is_empty() {
        return None;
    }
    let mut arts = Vec::with_capacity(items.len());
    let mut fam_names: BTreeSet<String> = BTreeSet::new();
    let mut num = 0i64;
    for item in &items {
        let title = first_child_tag_text(
            *item,
            &[
                "법령명한글",
                "자치법규명",
                "법령명",
                "안건명",
                "사건명",
                "의결명",
                "결정명",
                "조약명_한글",
                "조약명",
                "법령명영문",
                "별표명",
                "법령용어명",
                "일상용어명",
                "제목",
                "구분명",
            ],
        );
        let sub = first_child_tag_text(
            *item,
            &[
                "조문제목",
                "법령약칭명",
                "안건번호",
                "사건번호",
                "의결번호",
                "결정번호",
                "조약번호",
                "관련행정규칙명",
                "관련자치법규명",
                "관련법령명",
                "선고일자",
                "의결일자",
                "회신일자",
                "일련번호",
                "삭제일자",
                "제공건수",
                "출처",
                "동음이의어존재여부",
            ],
        );
        let own = if matches!(kind, "admbyl" | "ordinbyl" | "licbyl") {
            let rel = first_child_tag_text(*item, &["관련행정규칙명", "관련자치법규명", "관련법령명"]);
            if !rel.is_empty() {
                fam_names.insert(rel.clone());
                Some(rel)
            } else {
                None
            }
        } else if matches!(
            kind,
            "drlaw" | "lnkLs" | "lnkOrd" | "lsAbrv" | "oneview"
        ) || kind.ends_with("CgmExpc")
        {
            let fname = first_child_tag_text(*item, &["법령명한글", "자치법규명", "법령명"]);
            if !fname.is_empty() {
                fam_names.insert(fname.clone());
                Some(fname)
            } else {
                None
            }
        } else {
            None
        };
        let line = if !sub.is_empty() && sub != title {
            format!("{title} ({sub})")
        } else {
            title.clone()
        };
        push_rel_art_own(&mut arts, "목록", &mut num, title, vec![line], own);
    }
    let mut st = BTreeMap::new();
    st.insert("entries".to_string(), items.len() as i64);
    let page = first_tag_text(root, "page");
    let label = if page.is_empty() { stem.clone() } else { format!("p{page}") };
    let fams: Vec<String> = fam_names
        .into_iter()
        .map(|n| family_key(&n))
        .filter(|k| !k.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let mut law = base_doc_law(path, sha, kind);
    law.id = format!("{}_{}", kind.to_ascii_uppercase(), stem);
    law.name = format!("{} {label}", kind_name(kind));
    law.kind = kind_name(kind).to_string();
    law.articles = arts;
    law.doc_date = Some(String::new());
    law.old_version = Some(false);
    law.level = Some(CASE_LEVEL);
    law.fams = Some(fams);
    law.doc_stats = Some(st);
    Some(law)
}

/// roxmltree 는 재귀라 깊은 중첩에서 스택이 넘친다: 풀기 전에 깊이를 재어 명시 오류로 거부한다(#763).
fn check_depth(xml: &str) -> Result<(), String> {
    let d = crate::dom::nesting_depth(xml);
    if d > crate::dom::MAX_DEPTH {
        return Err(format!("XML 오류: document is nested too deeply (depth {d} > {})", crate::dom::MAX_DEPTH));
    }
    Ok(())
}

/// 비법령 XML 하나를 `Law` 레코드로 바꾼다. 해당 유형 문서가 아니거나 별표가 없으면 `Ok(None)`.
pub fn parse_doc_xml(path: &str, doc: &str) -> Result<Option<Law>, String> {
    Ok(parse_doc_xml_report(path, doc).map_err(|e| e.message)?.0)
}

/// `parse_doc_xml` 과 같고, 손상 수리 사실을 함께 돌려준다(#763). 실패해도 시도한 수리는 오류에 실린다.
pub fn parse_doc_xml_report(
    path: &str,
    doc: &str,
) -> Result<(Option<Law>, crate::Repairs), crate::ParseFailure> {
    let Some(cat) = category_of(doc) else {
        return Err(format!("알 수 없는 문서 유형: {doc}").into());
    };
    if cat == DocCategory::Statute {
        return parse_statute_doc(doc, path);
    }
    let raw = std::fs::read(path).map_err(|e| crate::ParseFailure::from(format!("{path}: {e}")))?;
    let sha = hex_sha256(&raw);
    // 법령 경로와 같은 디코드 정책을 쓴다: 선언의 encoding 을 읽고, 실패는 오류로 낸다(#763).
    let decoded = crate::decode(&raw).map_err(|e| crate::ParseFailure::from(format!("{path}: {e}")))?;
    let xml = decoded.into_owned();
    let mut repairs = crate::Repairs::default();
    check_depth(&xml).map_err(crate::ParseFailure::from)?;
    // 상한 안이라도 깊은 문서는 큰 스택에서 읽는다(debug 작은 스택 보호, #15 validNB).
    // 아래 변환(collect_elem_text 등)도 같은 재귀 깊이를 타므로 파싱과 함께 감싼다.
    let depth = crate::dom::nesting_depth(&xml);
    return crate::dom::with_big_stack(depth, || {
        parse_doc_xml_inner(path, doc, cat, sha, xml, &mut repairs)
    });
}

fn parse_doc_xml_inner(
    path: &str,
    doc: &str,
    cat: DocCategory,
    sha: String,
    xml: String,
    repairs: &mut crate::Repairs,
) -> Result<(Option<Law>, crate::Repairs), crate::ParseFailure> {
    let sanitized: String;
    let parsed = match Document::parse(&xml) {
        Ok(d) => d,
        Err(e) => {
            let (fixed, r) = crate::sanitize_xml_lossy_report(&xml);
            if r.is_empty() {
                return Err(format!("{path}: XML 오류: {e}").into());
            }
            sanitized = fixed;
            // 수리본은 원본과 깊이가 다를 수 있다: 깨진 주석/CDATA 닫힘이 복원되면
            // 원본에서 주석으로 묶여 있던 깊은 중첩이 실물화된다. 재파싱 전 다시 잰다(#15 BLK-2).
            if let Err(de) = check_depth(&sanitized) {
                return Err(crate::ParseFailure {
                    message: format!("{path}: {de}"),
                    repairs: r,
                });
            }
            // 수리본 깊이가 원본보다 깊으면 큰 스택 선택도 수리본 기준으로 다시 한다:
            // 원본 깊이 0(주석에 묶임) -> 수리본 401 같은 경우 상한 안이라도 작은
            // 호출 스택에서는 roxmltree 재귀가 넘칠 수 있다(#15 cue 검증).
            let sdepth = crate::dom::nesting_depth(&sanitized);
            if sdepth > 256 {
                return crate::dom::with_big_stack(sdepth, || {
                    match Document::parse(&sanitized) {
                        Ok(d) => convert_doc(path, doc, cat, sha, d, r),
                        Err(_) => Err(crate::ParseFailure {
                            message: format!("{path}: XML 오류: {e}"),
                            repairs: r,
                        }),
                    }
                });
            }
            match Document::parse(&sanitized) {
                Ok(d) => {
                    *repairs = r;
                    d
                }
                // 다시 읽기에 실패해도 시도한 수리가 오류 레코드에 남는다.
                Err(_) => {
                    return Err(crate::ParseFailure {
                        message: format!("{path}: XML 오류: {e}"),
                        repairs: r,
                    })
                }
            }
        }
    };
    convert_doc(path, doc, cat, sha, parsed, std::mem::take(repairs))
}

fn convert_doc(
    path: &str,
    doc: &str,
    cat: DocCategory,
    sha: String,
    parsed: Document,
    repairs: crate::Repairs,
) -> Result<(Option<Law>, crate::Repairs), crate::ParseFailure> {
    let root = parsed.root_element();
    let res = if is_search_list_root(doc, root) {
        parse_list_catalog(doc, root, path, sha)
    } else {
        match cat {
            DocCategory::Case => parse_case(doc, root, path, sha),
            DocCategory::Treaty => parse_trty(root, path, sha),
            DocCategory::Annex => parse_annex(doc, root, path, sha),
            DocCategory::EnglishLaw => parse_elaw(root, path, sha),
            DocCategory::Relation => parse_relation(doc, root, path, sha),
            DocCategory::Term => parse_term(doc, root, path, sha),
            DocCategory::Catalog => parse_list_catalog(doc, root, path, sha),
            DocCategory::Statute => unreachable!(),
        }
    };
    Ok((res, repairs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_plain_style() {
        assert_eq!(plain_style("허가할 수 없습니다."), "허가할 수 없다.");
        assert_eq!(plain_style("그러하지 않습니다."), "그러하지 않는다.");
        assert_eq!(plain_style("해당하는 것입니다."), "해당하는 것이다.");
        assert_eq!(plain_style("포함됩니다."), "포함된다.");
        assert_eq!(plain_style("인정할 수는 없다."), "인정할 수 없다.");
    }


    #[test]
    fn test_m2_pansi_section_preserved_prec_detc() {
        // M2 첫 조각 (ingest#3): 판시사항을 skip 통계로 버리지 않고
        // 구조화 섹션(sec 18)으로 보존한다. Positive: prec·detc 모두.
        let dir = std::env::temp_dir().join(format!("klaw_kdocs_m2pansi_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let prec_p = dir.join("prec.xml");
        std::fs::write(&prec_p, "<PrecService><판례정보일련번호>901</판례정보일련번호><사건번호>2024다901</사건번호><선고일자>20250101</선고일자><판시사항>「민법」 제618조 임대차의 종료 시 보증금 반환 의무</판시사항><판결요지>임대인은 보증금을 반환하여야 한다.</판결요지><판례내용>【주 문】\n상고를 기각한다.\n【이 유】\n본문</판례내용></PrecService>").unwrap();
        let prec = parse_doc_xml(prec_p.to_str().unwrap(), "prec").unwrap().unwrap();
        let pansi = prec.articles.iter().find(|a| a.code == Int::Small(18 * SEC)).expect("판시사항 섹션");
        assert!(pansi.paras[0].text.contains("보증금 반환 의무"));
        assert!(!prec.doc_stats.as_ref().unwrap().contains_key("skipped:판시사항"));
        assert_eq!(crate::ast_v1::format_art_code(&Int::Small(18 * SEC)), "판시사항");
        assert!(prec.articles.iter().any(|a| a.code == Int::Small(2 * SEC)));
        assert!(prec.articles.iter().any(|a| a.code == Int::Small(SEC)));
        let detc_p = dir.join("detc.xml");
        std::fs::write(&detc_p, "<DetcService><헌재결정례일련번호>902</헌재결정례일련번호><사건번호>2024헌마902</사건번호><종국일자>20250101</종국일자><판시사항>기본권 제한의 비례원칙 위반 여부</판시사항><결정요지>국가는 기본권을 보장하여야 한다.</결정요지><전문>【주 문】\n심판청구를 기각한다.\n【이 유】\n본문</전문></DetcService>").unwrap();
        let detc = parse_doc_xml(detc_p.to_str().unwrap(), "detc").unwrap().unwrap();
        assert!(detc.articles.iter().any(|a| a.code == Int::Small(18 * SEC) && a.paras[0].text.contains("비례원칙")));
        assert!(detc.articles.iter().any(|a| a.code == Int::Small(3 * SEC)));
        assert!(!detc.doc_stats.as_ref().unwrap().contains_key("skipped:판시사항"));
        // Negative: 빈 판시사항·빈 판결요지는 섹션을 만들지 않고 주문만으로 살아남는다.
        let empty_p = dir.join("prec_empty.xml");
        std::fs::write(&empty_p, "<PrecService><판례정보일련번호>903</판례정보일련번호><사건번호>2024다903</사건번호><선고일자>20250101</선고일자><판시사항></판시사항><판결요지></판결요지><판례내용>【주 문】\n상고를 기각한다.\n【이 유】\n본문</판례내용></PrecService>").unwrap();
        let empty = parse_doc_xml(empty_p.to_str().unwrap(), "prec").unwrap().unwrap();
        assert!(!empty.articles.iter().any(|a| a.code == Int::Small(18 * SEC)));
        assert!(!empty.articles.iter().any(|a| a.code == Int::Small(2 * SEC)));
        assert!(empty.articles.iter().any(|a| a.code == Int::Small(SEC)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_m2_pansi_text_identity_inv10() {
        // INV-10 양성/음성 대조: 판시사항과 판결요지·결정요지의 정규화 텍스트가
        // (1) 동일하면 중복 섹션 없이 요지 섹션 코드(2·3)를 보존한다(18로 가로채지 않는다).
        // (2) 다르면 두 섹션(18 + 2·3)을 모두 보존한다.
        // (3) 판시사항만 비면 18 섹션 없이 요지 섹션을 보존한다.
        let dir = std::env::temp_dir().join(format!("klaw_kdocs_m2pansi_inv10_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        // (1) 동일 텍스트 — prec: 판결요지(2*SEC) 보존, 18*SEC 미방출, 1회만 방출
        let same_p = dir.join("prec_same.xml");
        std::fs::write(&same_p, "<PrecService><판례정보일련번호>911</판례정보일련번호><사건번호>2024다911</사건번호><선고일자>20250101</선고일자><판시사항>임대인은 보증금을 반환하여야 한다.</판시사항><판결요지>임대인은 보증금을 반환하여야 한다.</판결요지><판례내용>【주 문】\n상고를 기각한다.\n【이 유】\n본문</판례내용></PrecService>").unwrap();
        let prec_same = parse_doc_xml(same_p.to_str().unwrap(), "prec").unwrap().unwrap();
        let summary = prec_same.articles.iter().find(|a| a.code == Int::Small(2 * SEC)).expect("동일 텍스트여도 판결요지(2*SEC) 보존");
        assert!(summary.paras[0].text.contains("보증금을 반환"));
        assert!(!prec_same.articles.iter().any(|a| a.code == Int::Small(18 * SEC)), "동일 텍스트는 판시사항으로 중복 방출하지 않는다");
        assert_eq!(prec_same.articles.iter().filter(|a| a.paras.iter().any(|p| p.text.contains("보증금을 반환"))).count(), 1);

        // (1) 동일 텍스트 — detc: 결정요지(3*SEC) 보존, 18*SEC 미방출
        let detc_same_p = dir.join("detc_same.xml");
        std::fs::write(&detc_same_p, "<DetcService><헌재결정례일련번호>912</헌재결정례일련번호><사건번호>2024헌마912</사건번호><종국일자>20250101</종국일자><판시사항>국가는 기본권을 보장하여야 한다.</판시사항><결정요지>국가는 기본권을 보장하여야 한다.</결정요지><전문>【주 문】\n심판청구를 기각한다.\n【이 유】\n본문</전문></DetcService>").unwrap();
        let detc_same = parse_doc_xml(detc_same_p.to_str().unwrap(), "detc").unwrap().unwrap();
        let summary = detc_same.articles.iter().find(|a| a.code == Int::Small(3 * SEC)).expect("동일 텍스트여도 결정요지(3*SEC) 보존");
        assert!(summary.paras[0].text.contains("기본권을 보장"));
        assert!(!detc_same.articles.iter().any(|a| a.code == Int::Small(18 * SEC)), "동일 텍스트는 판시사항으로 중복 방출하지 않는다");

        // (2) 다른 텍스트 — 판시사항(18)과 판결요지(2) 모두 보존
        let diff_p = dir.join("prec_diff.xml");
        std::fs::write(&diff_p, "<PrecService><판례정보일련번호>913</판례정보일련번호><사건번호>2024다913</사건번호><선고일자>20250101</선고일자><판시사항>「민법」 제618조 임대차의 종료 시 보증금 반환 의무</판시사항><판결요지>임대인은 보증금을 반환하여야 한다.</판결요지><판례내용>【주 문】\n상고를 기각한다.\n【이 유】\n본문</판례내용></PrecService>").unwrap();
        let prec_diff = parse_doc_xml(diff_p.to_str().unwrap(), "prec").unwrap().unwrap();
        assert!(prec_diff.articles.iter().any(|a| a.code == Int::Small(18 * SEC) && a.paras[0].text.contains("보증금 반환 의무")));
        assert!(prec_diff.articles.iter().any(|a| a.code == Int::Small(2 * SEC) && a.paras[0].text.contains("보증금을 반환")));

        // (3) 빈 판시사항 — 18*SEC 없이 판결요지(2*SEC)만 보존
        let empty_pansi_p = dir.join("prec_empty_pansi.xml");
        std::fs::write(&empty_pansi_p, "<PrecService><판례정보일련번호>914</판례정보일련번호><사건번호>2024다914</사건번호><선고일자>20250101</선고일자><판시사항>   </판시사항><판결요지>임대인은 보증금을 반환하여야 한다.</판결요지><판례내용>【주 문】\n상고를 기각한다.\n【이 유】\n본문</판례내용></PrecService>").unwrap();
        let prec_empty_pansi = parse_doc_xml(empty_pansi_p.to_str().unwrap(), "prec").unwrap().unwrap();
        assert!(!prec_empty_pansi.articles.iter().any(|a| a.code == Int::Small(18 * SEC)));
        assert!(prec_empty_pansi.articles.iter().any(|a| a.code == Int::Small(2 * SEC) && a.paras[0].text.contains("보증금을 반환")));
        assert!(!prec_empty_pansi.doc_stats.as_ref().unwrap().contains_key("skipped:판시사항"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_m2_pansi_plain_style_signature_and_emission_order_inv10() {
        // #43 2/2 validNB-1 해소 (INV-10 양성/음성 대조):
        // (1) 높임말·평서형 문체 차이만 있는 판시사항↔요지는 plain_style 정규화 서명으로
        //     중복 제거되어 요지 섹션 코드([2, 1] / [3, 1])만 남는다 (M-A plain_style-off 차단).
        // (2) 부분만 겹치는 서로 다른 본문은 중복 제거하지 않으며, 방출 순서가 반드시
        //     판시사항(18) → 요지(2·3) → 주문(1) 순서를 지킨다 (M-B 방출 순서 역전 차단).
        let dir = std::env::temp_dir().join(format!(
            "klaw_kdocs_m2pansi_order_style_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);

        let codes_of = |law: &Law| -> Vec<Int> { law.articles.iter().map(|a| a.code.clone()).collect() };

        // (1a) prec 문체 변형 동일 텍스트 -> [2*SEC, SEC, 19*SEC]
        let prec_style_p = dir.join("prec_style.xml");
        std::fs::write(
            &prec_style_p,
            "<PrecService><판례정보일련번호>921</판례정보일련번호><사건번호>2024다921</사건번호><선고일자>20250101</선고일자><판시사항>임대인은 보증금을 반환하여야 합니다.</판시사항><판결요지>임대인은 보증금을 반환하여야 한다.</판결요지><판례내용>【주 문】\n상고를 기각한다.\n【이 유】\n본문</판례내용></PrecService>",
        )
        .unwrap();
        let prec_style = parse_doc_xml(prec_style_p.to_str().unwrap(), "prec").unwrap().unwrap();
        assert_eq!(
            codes_of(&prec_style),
            vec![Int::Small(2 * SEC), Int::Small(SEC), Int::Small(19 * SEC)]
        );
        assert_eq!(prec_style.articles[0].paras[0].text, "임대인은 보증금을 반환하여야 한다.");
        assert!(prec_style.articles[2].no_sem);

        // (1b) detc 문체 변형 동일 텍스트 -> [3*SEC, SEC, 19*SEC]
        let detc_style_p = dir.join("detc_style.xml");
        std::fs::write(
            &detc_style_p,
            "<DetcService><헌재결정례일련번호>922</헌재결정례일련번호><사건번호>2024헌마922</사건번호><종국일자>20250101</종국일자><판시사항>국가는 기본권을 보장하여야 합니다.</판시사항><결정요지>국가는 기본권을 보장하여야 한다.</결정요지><전문>【주 문】\n심판청구를 기각한다.\n【이 유】\n본문</전문></DetcService>",
        )
        .unwrap();
        let detc_style = parse_doc_xml(detc_style_p.to_str().unwrap(), "detc").unwrap().unwrap();
        assert_eq!(
            codes_of(&detc_style),
            vec![Int::Small(3 * SEC), Int::Small(SEC), Int::Small(19 * SEC)]
        );
        assert!(detc_style.articles[2].no_sem);

        // (2a) prec 부분 중첩 상이 텍스트 -> 방출 순서 [18*SEC, 2*SEC, SEC, 19*SEC] + plain_style 정규화 확인
        let prec_order_p = dir.join("prec_order.xml");
        std::fs::write(
            &prec_order_p,
            "<PrecService><판례정보일련번호>923</판례정보일련번호><사건번호>2024다923</사건번호><선고일자>20250101</선고일자><판시사항>임대인은 보증금을 반환하여야 합니다.</판시사항><판결요지>임대인은 보증금을 반환하여야 하며 지체책임을 부담한다.</판결요지><판례내용>【주 문】\n상고를 기각한다.\n【이 유】\n본문</판례내용></PrecService>",
        )
        .unwrap();
        let prec_order = parse_doc_xml(prec_order_p.to_str().unwrap(), "prec").unwrap().unwrap();
        assert_eq!(
            codes_of(&prec_order),
            vec![
                Int::Small(18 * SEC),
                Int::Small(2 * SEC),
                Int::Small(SEC),
                Int::Small(19 * SEC)
            ]
        );
        assert_eq!(prec_order.articles[0].paras[0].text, "임대인은 보증금을 반환하여야 한다.");

        // (2b) detc 부분 중첩 상이 텍스트 -> 방출 순서 [18*SEC, 3*SEC, SEC, 19*SEC]
        let detc_order_p = dir.join("detc_order.xml");
        std::fs::write(
            &detc_order_p,
            "<DetcService><헌재결정례일련번호>924</헌재결정례일련번호><사건번호>2024헌마924</사건번호><종국일자>20250101</종국일자><판시사항>국가는 기본권을 보장하여야 합니다.</판시사항><결정요지>국가는 기본권을 보장하여야 하며 과잉금지원칙을 준수한다.</결정요지><전문>【주 문】\n심판청구를 기각한다.\n【이 유】\n본문</전문></DetcService>",
        )
        .unwrap();
        let detc_order = parse_doc_xml(detc_order_p.to_str().unwrap(), "detc").unwrap().unwrap();
        assert_eq!(
            codes_of(&detc_order),
            vec![
                Int::Small(18 * SEC),
                Int::Small(3 * SEC),
                Int::Small(SEC),
                Int::Small(19 * SEC)
            ]
        );
        assert_eq!(detc_order.articles[0].paras[0].text, "국가는 기본권을 보장하여야 한다.");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_blocks_and_jumun() {
        let j = jumun("【주 문】\n1. 상고를 기각한다.\n2. 비용은 원고가 부담한다.\n【이 유】\n본문");
        assert!(j.contains("상고를 기각한다."));
        let bs = blocks(&j);
        assert_eq!(bs, vec!["상고를 기각한다.", "비용은 원고가 부담한다."]);
    }

    #[test]
    fn test_parse_all_six_kinds() {
        let dir = std::env::temp_dir().join(format!("klaw_kdocs_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        let samples: &[(&str, &str)] = &[
            ("detc", "<DetcService><헌재결정례일련번호>101</헌재결정례일련번호><사건번호>2020헌마1</사건번호><종국일자>20220101</종국일자><결정요지>국가는 기본권을 보장하여야 한다.</결정요지><전문>【주 문】\n심판청구를 기각한다.\n【이 유】\n본문</전문><참조조문>「헌법」 제10조</참조조문></DetcService>"),
            ("prec", "<PrecService><판례정보일련번호>202</판례정보일련번호><사건번호>2021다1234</사건번호><선고일자>20220501</선고일자><판결요지>임대인은 보증금을 반환하여야 합니다.</판결요지><판례내용>【주 문】\n상고를 기각한다.\n【이 유】\n이유</판례내용><참조조문>「민법」 제618조</참조조문></PrecService>"),
            ("expc", "<ExpcService><법령해석례일련번호>303</법령해석례일련번호><안건번호>22-0001</안건번호><해석일자>20220601</해석일자><회답>신청인은 서류를 제출하여야 합니다.</회답><질의요지>「건축법」 제11조 관련</질의요지></ExpcService>"),
            ("decc", "<DeccService><행정심판례일련번호>404</행정심판례일련번호><사건번호>2022-0010</사건번호><의결일자>20220701</의결일자><재결요지>처분청은 처분을 취소하여야 한다.</재결요지><주문>피청구인의 처분을 취소한다.</주문></DeccService>"),
            ("trty", "<TrtyService><조약일련번호>505</조약일련번호><조약명_한글>테스트 조약</조약명_한글><조약번호>제1호</조약번호><발효일자>20200101</발효일자><국회비준동의여부>Y</국회비준동의여부><조약내용>[본문]\n제1조 당사국은 협력하여야 한다.\n제2조 당사국은 정보를 교환하여야 한다.\n제3조 이 조약은 발효한다.\n[/본문]</조약내용></TrtyService>"),
            ("licbyl", "<법령><기본정보><법령ID>606</법령ID><법령명_한글>테스트법 시행규칙</법령명_한글><법종구분>부령</법종구분><시행일자>20230101</시행일자></기본정보><별표><별표단위><별표구분>별표</별표구분><별표번호>0001</별표번호><별표가지번호>00</별표가지번호><별표제목>기준표(제3조 관련)</별표제목><별표내용>1. 사업자는 안전기준을 준수하여야 한다.</별표내용></별표단위></별표></법령>"),
        ];

        for (kind, xml) in samples {
            let p = dir.join(format!("{kind}.xml"));
            std::fs::write(&p, xml).unwrap();
            let law = parse_doc_xml(p.to_str().unwrap(), kind)
                .unwrap()
                .expect("should parse");
            assert_eq!(law.doc.as_deref(), Some(*kind));
            // 비법령 문서에서 빠지는 검사(부칙 신호·시행/유효기간·효력 기한)를 표시로 남긴다 (#843).
            assert_eq!(law.skipped_checks, vec!["add_signals", "eff_clause", "expiry"], "{kind}");
            assert!(!law.articles.is_empty(), "{kind} should have articles");
            if *kind == "licbyl" {
                assert!(law.articles[0].no_sem);
                assert_eq!(law.own_name.as_deref(), Some("테스트법 시행규칙"));
            }
            if *kind == "prec" {
                assert!(law.articles[0].paras[0].text.contains("반환하여야 한다."));
            }
        }

        // 확장 93종 스냅샷 비법령 4대 계열(SpecialDecc, CgmExpc, 위원회, 감사원 사전컨설팅) 검증
        let ext_samples: &[(&str, &str)] = &[
            ("ttSpecialDecc", "<SpecialDeccService><특별행정심판재결례일련번호>2040</특별행정심판재결례일련번호><청구번호>조심2024지1</청구번호><의결일자>2025.02.24</의결일자><재결요지>처분청은 과세처분을 취소하여야 합니다.</재결요지><주문>심판청구를 기각한다.</주문><관련법령>「지방세법」 제10조</관련법령></SpecialDeccService>"),
            ("moelCgmExpc", "<CgmExpcService><법령해석일련번호>30970</법령해석일련번호><안건번호>산안-990</안건번호><해석일자>20211022</해석일자><회답>사업주는 안전모를 지급하여야 합니다.</회답><관련법령>「산업안전보건법」 제38조</관련법령></CgmExpcService>"),
            ("nlrc", "<NlrcService><결정문일련번호>39265</결정문일련번호><사건번호>2024부해10</사건번호><등록일>20241101</등록일><판정요지>사용자는 근로자를 복직시켜야 한다.</판정요지><판정결과>구제신청을 인용한다.</판정결과></NlrcService>"),
            ("baiPvcs", "<BaiPvcsService><감사원사전컨설팅의견서일련번호>80</감사원사전컨설팅의견서일련번호><접수번호>23-56</접수번호><회답일자>20240108</회답일자><요지>교육청은 보조금을 지급할 수 있습니다.</요지><검토결과>「평생교육법」 제31조에 따라 지급하여야 한다.</검토결과></BaiPvcsService>"),
        ];
        for (kind, xml) in ext_samples {
            let p = dir.join(format!("{kind}.xml"));
            std::fs::write(&p, xml).unwrap();
            let law = parse_doc_xml(p.to_str().unwrap(), kind)
                .unwrap()
                .expect("ext doc should parse");
            assert_eq!(law.doc.as_deref(), Some(*kind));
            assert!(!law.articles.is_empty(), "{kind} should produce articles");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_xml_sanitize_fallback_relation_own_name_and_annex_titles() {
        let dir = std::env::temp_dir().join(format!("klaw_kdocs_sanitize_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // XML 보정 폴백 (C0 제어문자 + CDATA 밖 bare `&`) 및 Relation/Term own_name 테스트
        let broken_xml = format!(
            "<ExpcService><법령해석례일련번호>999</법령해석례일련번호><안건번호>26-1</안건번호><해석일자>20260101</해석일자><회답>A & B{} 처리하여야 한다.</회답></ExpcService>",
            '\u{000b}'
        );
        let bp = dir.join("broken_expc.xml");
        std::fs::write(&bp, &broken_xml).unwrap();
        let fixed = parse_doc_xml(bp.to_str().unwrap(), "expc").unwrap().expect("sanitized parse");
        assert!(fixed.articles[0].paras[0].text.contains("A & B"));

        let thd_xml = "<삼단비교><기본정보><법령ID>1</법령ID><법령명>테스트법</법령명><기준법령명>테스트법</기준법령명><시행령명>테스트법 시행령</시행령명><시행규칙명>테스트법 시행규칙</시행규칙명></기본정보><위임조문삼단비교><법률조문><조번호>1</조번호><조내용>제2조에 따른다.</조내용><시행령조문목록><시행령조문><조번호>3</조번호><조내용>법 제1조에 따른다.</조내용></시행령조문></시행령조문목록></법률조문></위임조문삼단비교></삼단비교>";
        let tp = dir.join("thd.xml");
        std::fs::write(&tp, thd_xml).unwrap();
        let thd = parse_doc_xml(tp.to_str().unwrap(), "thdCmp_deleg").unwrap().expect("thdCmp");
        assert_eq!(thd.articles.len(), 2);
        assert_eq!(thd.articles[0].own_name.as_deref(), Some("테스트법"));
        assert_eq!(thd.articles[1].own_name.as_deref(), Some("테스트법 시행령"));

        assert!(!default_no_lean("oldAndNew"));
        assert!(!default_no_lean("eflaw_history"));
        assert_eq!(crate::parse_annex_title("별표1,2(기준연한 등)"), vec![(1, Int::Small(1000)), (1, Int::Small(2000))]);
        assert_eq!(crate::parse_annex_title("별지1,2,5호서식"), vec![(2, Int::Small(1000)), (2, Int::Small(2000)), (2, Int::Small(5000))]);
        assert_eq!(crate::parse_annex_title("[별표] 폐기물처리시설"), vec![]);
        assert_eq!(crate::parse_annex_title("별표 1 및 제3조 관련"), vec![(1, Int::Small(1000))]);
        assert_eq!(
            crate::parse_annex_title("별표1~별표5"),
            (1..=5).map(|k| (1, Int::Small(k * 1000))).collect::<Vec<_>>()
        );
        assert_eq!(
            crate::parse_annex_title("별지제1호서식 - 별지제4호서식"),
            (1..=4).map(|k| (2, Int::Small(k * 1000))).collect::<Vec<_>>()
        );
        assert_eq!(
            crate::parse_annex_title("별지1호부터 별지23호서식"),
            (1..=23).map(|k| (2, Int::Small(k * 1000))).collect::<Vec<_>>()
        );
        assert_eq!(
            crate::parse_annex_title("[별표 1][별표 2]"),
            vec![(1, Int::Small(1000)), (1, Int::Small(2000))]
        );
        assert_eq!(crate::parse_annex_title("별지1 ~별지 48").len(), 48);

        // *byl 목록 카탈로그 항목별 own_name 추출 테스트 (admbyl / ordinbyl / licbyl)
        let byls = [
            (
                "admbyl",
                "<admRulBylSearch><admrulbyl><별표일련번호>11</별표일련번호><별표명>기준표(제3조 관련)</별표명><관련행정규칙명>테스트 훈령</관련행정규칙명></admrulbyl></admRulBylSearch>",
                "테스트 훈령",
            ),
            (
                "ordinbyl",
                "<licBylSearch><ordinbyl><별표일련번호>22</별표일련번호><별표명>신청서(제5조 관련)</별표명><관련자치법규명>서울특별시 테스트 조례</관련자치법규명></ordinbyl></licBylSearch>",
                "서울특별시 테스트 조례",
            ),
            (
                "licbyl",
                "<licBylSearch><licbyl><별표일련번호>33</별표일련번호><별표명>서식(제2조 관련)</별표명><관련법령명>테스트법 시행규칙</관련법령명></licbyl></licBylSearch>",
                "테스트법 시행규칙",
            ),
        ];
        for (kind, xml, expected_own) in byls {
            let p = dir.join(format!("{kind}_list.xml"));
            std::fs::write(&p, xml).unwrap();
            let law = parse_doc_xml(p.to_str().unwrap(), kind)
                .unwrap()
                .expect("list catalog should parse");
            assert_eq!(law.articles.len(), 1, "{kind} item count");
            assert_eq!(law.articles[0].own_name.as_deref(), Some(expected_own), "{kind} own_name");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_clean_case_blocks_and_trty_items() {
        let decc = clean_case_blocks(
            "decc",
            true,
            vec![
                "사건명 처분 취소청구 사건번호 2022-001 재결일자 2022. 1. 1. 재결결과 기각 처분청의 처분은 적법하다.".into(),
                "재결일자 2022. 11. 22".into(),
            ],
        );
        assert_eq!(decc, vec!["처분청의 처분은 적법하다."]);

        let detc = clean_case_blocks(
            "detc",
            false,
            vec![
                "법률은 헌법에 위반되지 아니한다. 청 구 인 김 ○ 룡 대리인 변호사 김 창 국".into(),
                "청 구 인 박 ○ 오 대리인 변호사 정 미 화".into(),
            ],
        );
        assert_eq!(detc, vec!["법률은 헌법에 위반되지 아니한다."]);

        let trty_body = "[본문]\n제1조\n일반규정\n(a) 당사국의 영역\n(b) 선박의 등록\n제2조\n최종규정\n1. 이 협정은 서명한 날부터 발효한다.\n[/본문]";
        let (arts, _) = parse_trty_articles(trty_body);
        assert_eq!(arts.len(), 2);
        assert_eq!(arts[0].title, "일반규정");
        assert_eq!(arts[0].paras.len(), 1);
        assert_eq!(arts[0].paras[0].items.len(), 2);
        assert_eq!(arts[1].title, "최종규정");
        assert_eq!(arts[1].text, "");
    }

    #[test]
    fn test_registry_90_kinds_and_doc_date() {
        assert_eq!(KINDS.len(), 90);
        let uniq: BTreeSet<&str> = KINDS.iter().copied().collect();
        assert_eq!(uniq.len(), 90);
        for &k in KINDS {
            assert!(!kind_name(k).is_empty(), "{k} missing kind_name");
            assert!(category_of(k).is_some(), "{k} missing category_of");
        }
        assert_eq!(doc_date("2022.8.29."), "20220829");
        assert_eq!(doc_date("2025.5.7."), "20250507");
        assert_eq!(doc_date("2022-01-05"), "20220105");
        assert_eq!(doc_date("2024년 5월 6일"), "20240506");
        assert_eq!(doc_date("20220101"), "20220101");
        assert_eq!(doc_date("20240520143022"), "20240520");
        assert_eq!(doc_date("２０２４.８.９."), "20240809");
        assert_eq!(doc_date("2024.2.29."), "20240229");
        assert_eq!(doc_date("제2023-1호 (2024. 5. 6.)"), "20240506");
        assert_eq!(doc_date("2023.0.0."), "");
        assert_eq!(doc_date("2023.2.29."), "");
        assert_eq!(doc_date("20230230"), "");
        assert_eq!(doc_date("제2023호 12항 15호"), "");
        assert_eq!(doc_date("2023112호 5번"), "");
        assert_eq!(doc_date(""), "");
        assert_eq!(doc_date("invalid"), "");

        // level_of 최장 일치 및 헌법기관 규칙·부처별 부령·자치법규 코드·학칙 정합성 확인
        assert_eq!(level_of("헌법", "대한민국헌법"), 0);
        assert_eq!(level_of("법률", "민법"), 1);
        assert_eq!(level_of("대통령령", "민법 시행령"), 2);
        assert_eq!(level_of("기획재정부령", "공무원 여비 규칙"), 3);
        assert_eq!(level_of("대법원규칙", "민사소송규칙"), 3);
        assert_eq!(level_of("감사원규칙", "감사원 감사사무 처리규칙"), 3);
        assert_eq!(level_of("훈령", "시험훈령"), 4);
        assert_eq!(level_of("학교규칙", "시험대학교 학칙"), 4);
        assert_eq!(level_of("C0001", "서울특별시 조례"), 5);
        assert_eq!(level_of("C0002", "서울특별시 규칙"), 6);
    }

    /// #118 validNB-2b: prec 선고일자는 단기 연도(서기+2333)로 들어오므로
    /// `valid_ymd`의 `DANGI_MIN_GY..=2200` 게이트에 걸려 `doc_date`가 빈 문자열이 되던
    /// 문제를 환원으로 해소한다. 양성/음성 대조를 모두 pin 한다.
    #[test]
    fn test_doc_date_normalizes_dangi_year() {
        // 양성: 실측 단기 표기(카탈로그 1951~1961 + 2333)와 하한 경계(서기 1900 + 2333)가 서기 일자로 환원된다.
        assert_eq!(doc_date("42330101"), "19000101");
        assert_eq!(doc_date("42841231"), "19511231");
        assert_eq!(doc_date("42931228"), "19601228");
        assert_eq!(doc_date("4294.12.31."), "19611231");
        // 음성 1: 게이트 안(서기) 입력은 환원 없이 그대로 통과한다.
        assert_eq!(doc_date("19511231"), "19511231");
        // 음성 2: 환원 후 달력 불능(2월 30일, 13월)은 빈 문자열 유지.
        assert_eq!(doc_date("42840230"), "");
        assert_eq!(doc_date("42841332"), "");
        // 음성 3: 환원 후에도 게이트 밖(2200 초과)이면 빈 문자열 — 무한 환원 금지.
        assert_eq!(doc_date("46661231"), "");
        // 음성 4: 2200 < y < 2333 은 환원 대상이 아니다.
        assert_eq!(doc_date("22010101"), "");
        // 음성 5: 경계 y == 2333 은 환원 결과가 0년이므로 빈 문자열.
        assert_eq!(doc_date("23330101"), "");
        // 음성 6: 환원 후 윤달 검증(1919 비윤년 / 1920 윤년).
        assert_eq!(doc_date("42520229"), "");
        assert_eq!(doc_date("42530229"), "19200229");
        // 음성 7: 환원 상·하한 — fetch 단기 허용(서기 1900..=1961, xml_util.rs:592) 밖의
        // 표기와 서기 하한(1900년) 미만 입력은 침묵 환원·수용하지 않는다 (#118 validNB-1, #131 validNB-1).
        assert_eq!(doc_date("18991231"), "");
        assert_eq!(doc_date("42321231"), "");
        assert_eq!(doc_date("41990101"), "");
        assert_eq!(doc_date("42950101"), "");
        assert_eq!(doc_date("44000101"), "");
        assert_eq!(normalize_ymd(4232, 12, 31), (4232, 12, 31));
        assert_eq!(normalize_ymd(4233, 1, 1), (1900, 1, 1));
    }

    /// #137 validNB-1: `normalize_ymd`의 하한 `DANGI_MIN_GY`는 `valid_ymd`의 하한과
    /// 같은 상수라 논리적으로 중복이다. 하한을 빼도 결과가 바뀌지 않음을 전 범위
    /// (gy 0..=2667 x m 0..=13 x d 0..=32)로 고정하고, 상한 `DANGI_MAX_GY`만
    /// 실질 제약을 제공함을 대조로 pin 한다.
    #[test]
    fn test_normalize_ymd_min_gy_guard_is_redundant_with_valid_ymd() {
        for gy in 0..=2667 {
            for m in 0..=13 {
                for d in 0..=32 {
                    let with_lower =
                        (DANGI_MIN_GY..=DANGI_MAX_GY).contains(&gy) && valid_ymd(gy, m, d);
                    let without_lower = gy <= DANGI_MAX_GY && valid_ymd(gy, m, d);
                    assert_eq!(
                        with_lower,
                        without_lower,
                        "하한 중복 불일치: gy={gy} m={m} d={d}"
                    );
                }
            }
        }
        // 하한이 중복인 이유: gy < DANGI_MIN_GY 면 valid_ymd 가 이미 거짓이다.
        assert!(!valid_ymd(DANGI_MIN_GY - 1, 1, 1));
        // 상한은 중복이 아니다: DANGI_MAX_GY 초과·2200 이하이면 valid_ymd 는 참이지만
        // normalize_ymd 의 범위 검사는 거짓이어서 환원하지 않는다.
        assert!(valid_ymd(DANGI_MAX_GY + 1, 1, 1));
        assert!(!(DANGI_MIN_GY..=DANGI_MAX_GY).contains(&(DANGI_MAX_GY + 1)));
    }

    #[test]
    fn test_parse_new_doc_families() {
        let dir = std::env::temp_dir().join(format!("klaw_kdocs_new_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let cases: &[(&str, &str)] = &[
            ("mojCgmExpc", "<CgmExpcService><법령해석일련번호>11</법령해석일련번호><안건번호>법무-1</안건번호><해석일자>20250520</해석일자><해석기관명>법무부</해석기관명><회답>허가하여야 합니다.</회답><질의요지>「출입국관리법」 제8조</질의요지></CgmExpcService>"),
            ("ntsCgmExpc", "<CgmExpc><page>1</page><cgmExpc><법령해석일련번호>12</법령해석일련번호><안건명>세법 해석</안건명><안건번호>서면-1</안건번호><해석일자>2024.3.5.</해석일자></cgmExpc></CgmExpc>"),
            ("acr", "<AcrService><의결서><결정문일련번호>13</결정문일련번호><기관명>국민권익위원회</기관명><의안번호>제2024-1호</의안번호><의결일>2024.8.9.</의결일><결정요지>권고한다.</결정요지><주문>시정권고 한다.</주문></의결서></AcrService>"),
            ("baiPvcs", "<BaiPvcsService><감사원사전컨설팅의견서일련번호>14</감사원사전컨설팅의견서일련번호><접수번호>24-001</접수번호><회답일자>20240626</회답일자><신청기관명>시험군</신청기관명><종합의견>적정하다.</종합의견></BaiPvcsService>"),
            ("ftc", "<FtcService><결정문일련번호>15</결정문일련번호><사건번호>2024서경1</사건번호><결정일자>2024.11.1.</결정일자><결정요지>사건번호 : 2024서경1</결정요지><주문>피심인은 행위를 중지하여야 한다.</주문></FtcService>"),
            ("nhrck", "<NhrckService><결정문일련번호>16</결정문일련번호><위원회명>국가인권위원회</위원회명><사건번호>24진정1</사건번호><의결일자>20240102</의결일자><판단요지>..</판단요지><결정요지>주의조치할 것을 권고한다.</결정요지><주문>주의조치할 것을 권고한다.</주문></NhrckService>"),
            ("nlrc", "<NlrcService><결정문일련번호>17</결정문일련번호><기관명>노동위원회</기관명><사건번호>중앙2024부해1</사건번호><등록일>2024.5.6.</등록일><판정요지>지배&#8228;개입에 해당한다.</판정요지></NlrcService>"),
            ("ttSpecialDecc", "<SpecialDeccService><특별행정심판재결례일련번호>18</특별행정심판재결례일련번호><사건번호>2024조심1</사건번호><의결일자>20240203</의결일자><재결청>조세심판원</재결청><재결요지>경정한다.<span style=\"display:none;\">숨김텍스트</span></재결요지><주문>경정한다.</주문></SpecialDeccService>"),
            ("admbyl", "<AdmRulService><행정규칙기본정보><행정규칙ID>19</행정규칙ID><행정규칙명>시험훈령</행정규칙명><행정규칙종류>훈령</행정규칙종류><발령일자>20240101</발령일자><소관부처명>시험부</소관부처명></행정규칙기본정보><별표><별표단위><별표구분>별표</별표구분><별표번호>0001</별표번호><별표가지번호>00</별표가지번호><별표제목>기준</별표제목><별표내용>1. 기준을 준수하여야 한다.</별표내용></별표단위></별표></AdmRulService>"),
            ("ordinbyl", "<LawService><자치법규기본정보><자치법규ID>20</자치법규ID><자치법규명>시험조례</자치법규명><자치법규종류>조례</자치법규종류><시행일자>20240101</시행일자><지자체기관명>시험시</지자체기관명></자치법규기본정보><별표><별표단위><별표구분>서식</별표구분><별표번호>0001</별표번호><별표가지번호>00</별표가지번호><별표제목>신청서</별표제목><별표내용>1. 신청서를 제출하여야 한다.</별표내용></별표단위></별표></LawService>"),
            ("school", "<AdmRulService><행정규칙기본정보><행정규칙ID>21</행정규칙ID><행정규칙명>시험학칙</행정규칙명><행정규칙종류>학교규정</행정규칙종류><발령일자>20240101</발령일자></행정규칙기본정보><조문내용>제1조(목적) 이 규정은 시험을 목적으로 한다.</조문내용></AdmRulService>"),
            ("eflaw_current", "<법령><기본정보><법령ID>22</법령ID><법령명_한글>시험법</법령명_한글><법종구분>법률</법종구분><시행일자>20240101</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조(목적) 이 법은 시험을 목적으로 한다.</조문내용></조문단위></조문></법령>"),
            ("eflaw_history", "<법령><기본정보><법령ID>23</법령ID><법령명_한글>구시험법</법령명_한글><법종구분>법률</법종구분><시행일자>20100101</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조(목적) 구 법이다.</조문내용></조문단위></조문></법령>"),
            ("elaw", "<Law><InfSection><lsId>24</lsId><ancYd>20240101</ancYd><lsNmEng>TEST ACT</lsNmEng></InfSection><JoSection><Jo><joNo>0001</joNo><joBrNo>00</joBrNo><joTtl>Purpose</joTtl><joCts>Article 1 test</joCts></Jo></JoSection></Law>"),
            ("oldAndNew", "<OldAndNewService><신조문_기본정보><법령ID>25</법령ID><법령명>시험법</법령명><법종구분>법률</법종구분><시행일자>20240101</시행일자></신조문_기본정보><구조문목록><조문>제1조 구</조문></구조문목록><신조문목록><조문>제1조 신</조문></신조문목록></OldAndNewService>"),
            ("thdCmp_cite", "<ThdCmpLawXService><기본정보><법령ID>26</법령ID><법령명>시험법</법령명></기본정보><인용조문삼단비교><법률조문><조번호>0001</조번호><조제목>목적</조제목><조내용>제1조 내용</조내용></법률조문></인용조문삼단비교></ThdCmpLawXService>"),
            ("lsDelegated", "<lsDelegated><법령><법령정보><법령ID>27</법령ID><법령명>시험법</법령명><시행일자>20240101</시행일자></법령정보><위임조문정보><조정보><조문번호>3</조문번호><조문제목>위임</조문제목></조정보><위임정보><위임구분>시행령</위임구분><위임법령제목>시험법 시행령</위임법령제목><조항호목>제3조</조항호목><라인텍스트>대통령령으로 정한다</라인텍스트></위임정보></위임조문정보></법령></lsDelegated>"),
            ("lsRlt", "<lsRltSearch><법령><기준법령ID>28</기준법령ID><기준법령명>시험법</기준법령명><관련법령><관련법령ID>29</관련법령ID><관련법령명>시험법 시행령</관련법령명><법령간관계>하위법</법령간관계></관련법령></법령></lsRltSearch>"),
            ("lsStmd", "<법령체계도><기본정보><법령ID>30</법령ID><법령명>시험법</법령명><법종구분>법률</법종구분><시행일자>20240101</시행일자></기본정보><상하위법><시행령><기본정보><법령ID>31</법령ID><법령명>시험법 시행령</법령명><법종구분>대통령령</법종구분></기본정보></시행령></상하위법></법령체계도>"),
            ("lstrm", "<LsTrmService><법령용어일련번호>101</법령용어일련번호><법령용어명_한글>용어A</법령용어명_한글><출처>시험법[법률 제1호]</출처><법령용어정의>정의A를 말한다.</법령용어정의><법령용어일련번호>102</법령용어일련번호><법령용어명_한글>용어B</법령용어명_한글><출처>시험법[법률 제1호]</출처><법령용어정의>정의B를 말한다.</법령용어정의></LsTrmService>"),
            ("lstrmRltJo", "<lstrmRltJoService><법령용어><법령용어명>용어A</법령용어명><연계법령><법령명>시험법</법령명><조번호>0001</조번호><조가지번호>00</조가지번호><조문내용>제1조 본문</조문내용></연계법령></법령용어></lstrmRltJoService>"),
            ("delHst", "<LawSearch><page>1</page><law><일련번호>32</일련번호><구분명>행정규칙</구분명><삭제일자>20241117</삭제일자></law></LawSearch>"),
        ];

        for (kind, xml) in cases {
            let p = dir.join(format!("{kind}.xml"));
            std::fs::write(&p, xml).unwrap();
            let law = parse_doc_xml(p.to_str().unwrap(), kind)
                .unwrap()
                .unwrap_or_else(|| panic!("{kind} should parse"));
            assert_eq!(law.doc.as_deref(), Some(*kind));
            assert!(!law.articles.is_empty(), "{kind} should have articles");
            if *kind == "nhrck" {
                assert_eq!(law.articles.len(), 1, "nhrck should dedup identical sections");
            }
            if *kind == "ttSpecialDecc" {
                let txt = &law.articles[0].paras[0].text;
                assert!(!txt.contains("숨김텍스트"));
            }
            if *kind == "nlrc" {
                assert!(law.articles[0].paras[0].text.contains("지배․개입"));
            }
            if *kind == "lstrm" {
                assert_eq!(law.articles.len(), 2);
            }
            if *kind == "eflaw_history" {
                assert_eq!(law.old_version, Some(true));
                assert!(law.id.starts_with("EFLAW_HISTORY_"));
            }
        }

        // Empty list page returns Ok(None)
        let empty_p = dir.join("lsAbrv.xml");
        std::fs::write(&empty_p, "<LawSearch><target>lsAbrv</target><totalCnt>0</totalCnt></LawSearch>").unwrap();
        assert!(parse_doc_xml(empty_p.to_str().unwrap(), "lsAbrv").unwrap().is_none());

        // eflaw_upcoming: 동일 법령ID 의 서로 다른 MST 파일이 고유 ID 를 유지해야 27.59% 충돌 탈락이 없다 (#496)
        let up_xml_a = "<법령><기본정보><법령ID>001234</법령ID><법령명_한글>시험예정법</법령명_한글><법종구분>법률</법종구분><시행일자>20270101</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조(목적) 1차 개정안이다.</조문내용></조문단위></조문></법령>";
        let up_xml_b = "<법령><기본정보><법령ID>001234</법령ID><법령명_한글>시험예정법</법령명_한글><법종구분>법률</법종구분><시행일자>20270701</시행일자></기본정보><조문><조문단위><조문번호>1</조문번호><조문내용>제1조(목적) 2차 개정안이다.</조문내용></조문단위></조문></법령>";
        let up_a = dir.join("270001.xml");
        let up_b = dir.join("270002.xml");
        std::fs::write(&up_a, up_xml_a).unwrap();
        std::fs::write(&up_b, up_xml_b).unwrap();
        let law_a = parse_doc_xml(up_a.to_str().unwrap(), "eflaw_upcoming").unwrap().unwrap();
        let law_b = parse_doc_xml(up_b.to_str().unwrap(), "eflaw_upcoming").unwrap().unwrap();
        assert_ne!(law_a.id, law_b.id);
        assert_eq!(law_a.id, "EFLAW_UPCOMING_001234_270001");
        assert_eq!(law_b.id, "EFLAW_UPCOMING_001234_270002");

        // 동일 MST 의 다중 시행일({mst}_{efYd}.xml) 파일도 eflaw 3종 모두 고유 ID 를 유지한다 (#525)
        let up_c = dir.join("270001_20270101.xml");
        let up_d = dir.join("270001_20270701.xml");
        std::fs::write(&up_c, up_xml_a).unwrap();
        std::fs::write(&up_d, up_xml_b).unwrap();
        let cur_c = parse_doc_xml(up_c.to_str().unwrap(), "eflaw_current").unwrap().unwrap();
        let cur_d = parse_doc_xml(up_d.to_str().unwrap(), "eflaw_current").unwrap().unwrap();
        assert_eq!(cur_c.id, "EFLAW_CURRENT_001234_270001_20270101");
        assert_eq!(cur_d.id, "EFLAW_CURRENT_001234_270001_20270701");

        // *CgmExpc: 회신일 누락 시 <등록일시> 기반 reg_date 추출 및 빈 본문 emptyBody 집계 (#493)
        let cgm_p = dir.join("mojCgmExpc_reg.xml");
        std::fs::write(
            &cgm_p,
            "<CgmExpcService><법령해석일련번호>77</법령해석일련번호><안건번호>법무-77</안건번호><해석일자>2023.0.0.</해석일자><등록일시>2026-03-15 09:10:11</등록일시></CgmExpcService>",
        )
        .unwrap();
        let cgm = parse_doc_xml(cgm_p.to_str().unwrap(), "mojCgmExpc").unwrap().unwrap();
        assert_eq!(cgm.doc_date.as_deref(), Some(""));
        assert_eq!(cgm.reg_date.as_deref(), Some("20260315"));
        let st = cgm.doc_stats.as_ref().unwrap();
        assert_eq!(st.get("emptyBody").copied(), Some(1));
        assert_eq!(st.get("regDateFallback").copied(), Some(1));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_trty_annex_articles_not_dropped_or_merged() {
        let body = "[본문]\n제1조 목적\n이 조약은 협력을 목적으로 한다.\n제2조 정의\n용어를 정의한다.\n제3조 이행\n당사국은 이행한다.\n[부속서]\n제1조 부속서 목적\n부속서의 목적을 정한다.\n제2조 부속서 절차\n부속서의 절차를 정한다.\n[/본문]";
        let (arts, contiguous) = parse_trty_articles(body);
        assert!(contiguous, "본칙 1~3조 연속성이 유지되어야 함 (#543)");
        assert_eq!(arts.len(), 5, "본칙 3조 + 부속서 2조 = 5조여야 함 (#543)");
        assert!(!arts[2].text.contains("부속서의 목적"), "부속서 조문이 본칙 제3조에 병합되면 안 됨");
        assert_ne!(arts[3].code, arts[0].code, "부속서 제1조 code 는 본칙 제1조와 충돌하면 안 됨");

        // #631: 조문 본문 줄이 '별첨에…'/'부속서의…'/'Annex to…'로 시작해도 섹션 마커로 오인해 본문을 자르거나 코드를 밀지 않아야 함
        let prose_body = "[본문]\n제1조 범위\n당사국은 다음을 적용한다.\n별첨에 규정된 바에 따라 이행한다.\n제2조 절차\n부속서의 규정은 본문에 따른다.\nANNEX to this Agreement shall apply.\n제3조 효력\n효력을 가진다.\n[/본문]";
        let (parts, pcontig) = parse_trty_articles(prose_body);
        assert!(pcontig);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].code, Int::Small(1000));
        assert_eq!(parts[1].code, Int::Small(2000));
        assert_eq!(parts[2].code, Int::Small(3000));
        assert!(parts[0].text.contains("별첨에 규정된 바에 따라"));
        assert!(parts[1].text.contains("부속서의 규정은 본문에 따른다"));
    }

    #[test]
    fn test_trty_citation_lines_do_not_become_articles() {
        // ingest#15: 조약 본문 행의 조문 인용(`제10조에 따라`, `제3조제1항`,
        // `제1조약`)이 새 조로 오인되면 가짜 조 뒤의 실제 조가 역행 코드로
        // 전부 건너뛰어져 조문 구조가 연쇄 소실된다. 법령 경로의 인용 행
        // 가드(art_split 경계 + art_citation_line)를 조약 경로에도 적용한다.
        let body = "[본문]\n제1조 목적\n이 조약은 협력을 목적으로 한다.\n제2조 적용\n제10조에 따라 당사국은 통보하여야 한다.\n제3조제1항의 규정은 적용하지 아니한다.\n제1조약의 당사국은 협의하여야 한다.\n제9조의2에 따라 별도로 정한다.\n제3조 제1항에 따라 이행한다.\n제3조 및 제4조의 규정은 준용한다.\n제3조 의 규정에 따라 정한다.\n제3조(목적)에 따라 정한다.\n제3조\u{00a0}의 규정은 준용한다.\n제3조 절차\n당사국은 절차를 따른다.\n제4조 효력\n이 조약은 발효한다.\n[/본문]";
        let (arts, contiguous) = parse_trty_articles(body);
        assert!(contiguous, "인용 행이 본칙 연속성을 깨면 안 됨: {:?}", arts.iter().map(|a| &a.code).collect::<Vec<_>>());
        let codes: Vec<_> = arts.iter().map(|a| a.code.clone()).collect();
        assert_eq!(codes, vec![Int::Small(1000), Int::Small(2000), Int::Small(3000), Int::Small(4000)]);
        for cite in ["제10조에 따라", "제3조제1항의 규정", "제1조약의 당사국", "제9조의2에 따라", "제3조 제1항에 따라", "제3조 및 제4조", "제3조 의 규정", "제3조(목적)에 따라", "의 규정은 준용한다"] {
            assert!(arts[1].text.contains(cite), "인용 행이 제2조 본문에 남아야 함: {cite} / {}", arts[1].text);
        }

        // 양성 대조: 제목 괄호 뒤 본문이 붙은 조, 가지번호 조, 콜론 조,
        // 제목 없는 조 본문(`제2조 이 조약은`)은 계속 조 머리로 인식한다.
        let heads = "[본문]\n제1조(목적)이 조약은 협력을 목적으로 한다.\n제2조 이 조약은 모든 당사국에 적용한다.\n제2조의2 특례\n특례를 정한다.\n제3조: 효력\n이 조약은 발효한다.\n제4조\u{3000}발효\n발효일을 정한다.\n[/본문]";
        let (harts, hcontig) = parse_trty_articles(heads);
        assert!(hcontig, "실제 조 머리가 인용으로 오인되면 안 됨: {:?}", harts.iter().map(|a| &a.code).collect::<Vec<_>>());
        let hcodes: Vec<_> = harts.iter().map(|a| a.code.clone()).collect();
        assert_eq!(hcodes, vec![Int::Small(1000), Int::Small(2000), Int::Small(2002), Int::Small(3000), Int::Small(4000)]);
        assert!(harts[0].text.contains("이 조약은 협력을 목적으로 한다"));
    }

    #[test]
    fn test_trty_article_head_review56_regressions() {
        // PR #56 적대 리뷰 BLK-1/BLK-2/NB-1/NB-2 양성 대조: 미치환 공백
        // 엔티티, 전문가·제M조·무괄호 명사구 표제, 중첩 괄호 표제,
        // 다음 줄 부속서 마커·전각 항 표지는 실제 조 머리다 (INV-02/10).
        let heads = "[본문]\n제1조&nbsp;정의\n용어를 정의한다.\n제2조&NBSP;전문가\n전문가를 둔다.\n제3조 전문가 및 증인\n증인을 둔다.\n제4조 제1조와 제2조에 따른 특권의 포기\n특권을 포기한다.\n제5조(우편물(EMS)의 취급)\n우편물을 취급한다.\n제6조 본문 개정 절차\n절차를 정한다.\n제7조 규정의 유형\n유형을 정한다.\n제8조 전문과 의정서의 관계\n관계를 정한다.\n제9조&amp;nbsp;효력\n효력을 가진다.\n제10조&#160;개정\n개정을 정한다.\n[/본문]";
        let (arts, contiguous) = parse_trty_articles(heads);
        assert!(contiguous, "실제 조 머리가 인용으로 오인되면 안 됨: {:?}", arts.iter().map(|a| &a.code).collect::<Vec<_>>());
        let codes: Vec<_> = arts.iter().map(|a| a.code.clone()).collect();
        assert_eq!(codes, (1..=10).map(|n| Int::Small(n * 1000)).collect::<Vec<_>>());

        // NB-2: 제목 없는 조 다음 줄의 [부속서]는 섹션 마커로 남아야 한다.
        let annex = "[본문]\n제1조 목적\n목적을 정한다.\n제2조 적용\n적용을 정한다.\n제3조\n[부속서]\n제1조 부속규정\n부속규정을 정한다.\n제2조 부속절차\n부속절차를 정한다.\n[/본문]";
        let (aarts, acontig) = parse_trty_articles(annex);
        assert!(acontig, "부속서 리셋이 유지되어야 함: {:?}", aarts.iter().map(|a| &a.code).collect::<Vec<_>>());
        let acodes: Vec<_> = aarts.iter().map(|a| a.code.clone()).collect();
        assert_eq!(acodes, vec![Int::Small(1000), Int::Small(2000), Int::Small(3000), Int::Small(1001000), Int::Small(1002000)]);

        // NB-2: 다음 줄 전각 항 표지 （1）은 조 머리에 삼켜지면 안 된다.
        let para = "[본문]\n제1조\n（1） 첫째 사항을 정한다.\n제2조 적용\n적용을 정한다.\n제3조 효력\n효력을 가진다.\n[/본문]";
        let (parts, pcontig) = parse_trty_articles(para);
        assert!(pcontig);
        assert!(parts[0].text.contains("（1）") || parts[0].title.contains("（1）"), "전각 항 표지가 남아야 함: title={} text={}", parts[0].title, parts[0].text);

        // 음성 대조: 각 호/항/목+조사, 열거 쉼표·중점, 외의/중, 엔티티 뒤
        // 조사, 기대 조 번호와 같아도 문장형인 본문·규정·전문 인용,
        // 중첩 괄호 제목 뒤 조사는 인용 행으로 남아야 한다 (INV-10).
        let cites = "[본문]\n제1조 목적\n목적을 정한다.\n제2조 적용\n제10조 각 호의 어느 하나에 해당하는 경우\n제10조 각 항을 적용한다.\n제10조(송금), 제12조(수용 및 보상)에 따라 정한다.\n제10조 외의 규정은 적용하지 아니한다.\n제10조 중의 규정은 준용한다.\n제10조·제12조에 따라 정한다.\n제10조&nbsp;에 따라 정한다.\n제3조 규정에 따라 정한다.\n제3조 본문의 규정은 준용한다.\n제3조 전문이 적용된다.\n제3조 제4조의 규정\n제10조 각 조의 규정은 준용한다.\n제10조(우편물(EMS)의 취급)에 따라 정한다.\n제3조 절차\n절차를 따른다.\n제4조 효력\n효력을 가진다.\n[/본문]";
        let (carts, ccontig) = parse_trty_articles(cites);
        assert!(ccontig, "인용 행이 본칙 연속성을 깨면 안 됨: {:?}", carts.iter().map(|a| &a.code).collect::<Vec<_>>());
        let ccodes: Vec<_> = carts.iter().map(|a| a.code.clone()).collect();
        assert_eq!(ccodes, vec![Int::Small(1000), Int::Small(2000), Int::Small(3000), Int::Small(4000)]);
        for cite in ["각 호의 어느 하나", "각 항을 적용한다", "(송금), 제12조", "외의 규정은", "중의 규정은", "제10조·제12조", "규정에 따라 정한다", "본문의 규정은", "전문이 적용된다", "제3조 제4조의 규정", "각 조의 규정은", "(EMS)의 취급)에 따라"] {
            assert!(carts[1].text.contains(cite), "인용 행이 제2조 본문에 남아야 함: {cite} / {}", carts[1].text);
        }
    }

    #[test]
    fn test_trty_article_head_review56_blk2_residual_patterns() {
        // PR #56 적대 재검증 BLK 잔여 4종 양성 대조 (INV-02/10):
        // ① 제목 선두 인용부호, ② 명사 제목 말미 음절, ③ 개정 병기 표제와
        // 무제목 같은 줄 본문·항 표지, ④ `제 N 조` 공백+제목 붙여쓰기.
        let quote = "[본문]\n제1조 목적\n목적을 정한다.\n제2조 정의\n용어를 정의한다.\n제3조 협력\n협력한다.\n제4조 「파리협정」에 따른 자발적 협력\n협력한다.\n제5조 「1994년의 상표법조약」 및 이 조약의 적용\n적용한다.\n제6조 『시험협정』에 관한 절차\n절차를 정한다.\n제7조 효력\n효력을 가진다.\n[/본문]";
        let (arts, contiguous) = parse_trty_articles(quote);
        assert!(contiguous, "인용부호 표제가 탈락하면 안 됨: {:?}", arts.iter().map(|a| &a.code).collect::<Vec<_>>());
        assert_eq!(
            arts.iter().map(|a| a.code.clone()).collect::<Vec<_>>(),
            (1..=7).map(|n| Int::Small(n * 1000)).collect::<Vec<_>>()
        );
        assert!(arts[3].title.contains("파리협정"), "인용부호 표제가 남아야 함: {}", arts[3].title);

        let suffix = "[본문]\n제1조 목적\n목적을 정한다.\n제2조 적용\n적용한다.\n제3조 절차\n절차를 정한다.\n제4조 제1조, 제2조 및 제3조의 제한\n제한한다.\n제5조 제1조 및 제2조의 징수\n징수한다.\n제6조 제1조 및 제2조의 권한\n권한을 정한다.\n제7조 제1조 및 제2조의 보수\n보수를 정한다.\n제8조 효력\n효력을 가진다.\n[/본문]";
        let (arts, contiguous) = parse_trty_articles(suffix);
        assert!(contiguous, "명사 제목이 문장 조각으로 오판되면 안 됨: {:?}", arts.iter().map(|a| &a.code).collect::<Vec<_>>());
        assert_eq!(arts.len(), 8);

        let amend = "[본문]\n제1조 목적\n목적을 정한다.\n제2조 정의\n용어를 정의한다.\n제3조 적용\n적용한다.\n제4조 절차\n절차를 정한다.\n제5조 협력\n협력한다.\n제6조 이행\n이행한다.\n제7조 통보\n통보한다.\n제8조 협의\n협의한다.\n제9조 (제138조의2 추가) 제138조에 따라 제출된 제안의 개정 절차\n절차를 정한다.\n제10조 효력\n효력을 가진다.\n[/본문]";
        let (arts, contiguous) = parse_trty_articles(amend);
        assert!(contiguous, "개정 병기 표제가 탈락하면 안 됨: {:?}", arts.iter().map(|a| &a.code).collect::<Vec<_>>());
        assert_eq!(arts.len(), 10);

        let untitled = "[본문]\n제1조 이 조약은 선박에 적용한다.\n제2조 당사국은 조치를 취한다.\n제3조 제4조 및 제5조의 규정에 따를 것을 조건으로:\n선박은 입항할 수 있다.\n제4조 제3조는 다음의 경우에는 적용되지 아니한다:\n예외를 정한다.\n제5조 당사국은 통보하여야 한다.\n제6조 (1) 제3조 및 제9조의 위반은 처벌한다.\n제7조 효력\n효력을 가진다.\n제8조 (a) 당사국은 협의한다.\n[/본문]";
        let (arts, contiguous) = parse_trty_articles(untitled);
        assert!(contiguous, "무제목 같은 줄 본문이 탈락하면 안 됨: {:?}", arts.iter().map(|a| &a.code).collect::<Vec<_>>());
        assert_eq!(
            arts.iter().map(|a| a.code.clone()).collect::<Vec<_>>(),
            (1..=8).map(|n| Int::Small(n * 1000)).collect::<Vec<_>>()
        );
        assert!(
            arts[5].paras.first().and_then(|p| p.items.first()).is_some_and(|i| i.text.contains("위반은 처벌한다")),
            "항 표지 뒤 본문이 항목으로 남아야 함: {:?}",
            arts[5].paras.iter().flat_map(|p| p.items.iter().map(|i| &i.text)).collect::<Vec<_>>()
        );

        let spaced = "[본문]\n제 1 조 정 의\n용어를 정의한다.\n제 2 조투자의 증진 및 보호\n투자를 보호한다.\n제 3 조내국민 대우 및 최혜국 대우 규정\n대우를 정한다.\n제 4 조발 효\n발효일을 정한다.\n제 5 조 절차\n절차를 정한다.\n[/본문]";
        let (arts, contiguous) = parse_trty_articles(spaced);
        assert!(contiguous, "공백 표기 붙여쓰기 표제가 탈락하면 안 됨: {:?}", arts.iter().map(|a| &a.code).collect::<Vec<_>>());
        assert_eq!(arts.len(), 5);

        // 음성 대조: 같은 형태의 인용 행은 기대 조 번호와 같아도 조가 되면
        // 안 된다 (INV-10).
        let cites = "[본문]\n제1조 목적\n목적을 정한다.\n제2조 적용\n제3조 「시험법」에 따라 정한다.\n제3조 「시험법」의 규정은 준용한다.\n제3조 제1조 및 제2조에 따라 필요한 경우\n제3조 제1조 및 제2조를 적용할 수\n제3조 (제9조 개정) 제4조의 규정\n제3조 규정에 따라 정한다.\n제 3 조에 따라 정한다.\n제 3 조약의 당사국은 협의한다.\n제 3 조제1항의 규정은 준용한다.\n제3조 절차\n절차를 정한다.\n제4조 효력\n효력을 가진다.\n[/본문]";
        let (arts, contiguous) = parse_trty_articles(cites);
        assert!(contiguous, "인용 행이 본칙 연속성을 깨면 안 됨: {:?}", arts.iter().map(|a| &a.code).collect::<Vec<_>>());
        assert_eq!(
            arts.iter().map(|a| a.code.clone()).collect::<Vec<_>>(),
            vec![Int::Small(1000), Int::Small(2000), Int::Small(3000), Int::Small(4000)]
        );
        for cite in [
            "「시험법」에 따라 정한다",
            "「시험법」의 규정은 준용한다",
            "필요한 경우",
            "적용할 수",
            "(제9조 개정) 제4조의 규정",
            "규정에 따라 정한다",
            "제 3 조에 따라 정한다",
            "제 3 조약의 당사국",
            "제 3 조제1항의 규정",
        ] {
            assert!(arts[1].text.contains(cite), "인용 행이 제2조 본문에 남아야 함: {cite} / {}", arts[1].text);
        }

        // 무제목 문맥에서도 표제 조각형 인용은 조가 되면 안 된다.
        let fragment = "[본문]\n제1조 이 조약은 선박에 적용한다.\n제2조 당사국은 조치를 취한다.\n제3조 제4조의 규정\n제3조 당사국은 이행한다.\n제4조 효력\n효력을 가진다.\n[/본문]";
        let (arts, contiguous) = parse_trty_articles(fragment);
        assert!(contiguous);
        assert_eq!(arts.len(), 4);
        assert!(arts[1].text.contains("제3조 제4조의 규정"), "조각 인용이 본문에 남아야 함: {}", arts[1].text);
    }

    #[test]
    fn test_trty_article_head_snapshot_residuals() {
        // PR #56 재검증 BLK 잔여 15건 패턴: 인용부호 표제, 공백 누락
        // 표제, 자간 띄어쓰기, 또는/위한 표지, 부속서 제목, 연속 항 본문.
        let heads = "[본문]\n제1조  「무국적자」라는 용어의 정의\n용어를 정의한다.\n제2조 부속서\n부속서를 정한다.\n제3조제품의 교환\n제품을 교환한다.\n제4조 과 금\n과금을 정한다.\n제5조 의 장\n의장을 둔다.\n제6조 제4조 또는 제5조의 불이행\n불이행을 정한다.\n제7조 제1조, 제2조 및 제3조를 위한 영토\n영토를 정한다.\n제8조 효력\n효력을 가진다.\n[/본문]";
        let (arts, contiguous) = parse_trty_articles(heads);
        assert!(contiguous, "잔존 패턴이 탈락하면 안 됨: {:?}", arts.iter().map(|a| &a.code).collect::<Vec<_>>());
        assert_eq!(arts.iter().map(|a| a.code.clone()).collect::<Vec<_>>(),
            (1..=8).map(|n| Int::Small(n * 1000)).collect::<Vec<_>>());

        // 무제목 첫 조 인용부호 문장 + 연속 항 본문
        let untitled = "[본문]\n제1조  「국제교육국」이라는 명칭의 기관을 이에 설치한다.\n제2조  제2항. 각국 정부는 협력한다.\n제3조  제8항. 이 협정은 발효한다.\n[/본문]";
        let (uarts, ucontig) = parse_trty_articles(untitled);
        assert!(ucontig, "무제목 첫 조가 탈락하면 안 됨: {:?}", uarts.iter().map(|a| &a.code).collect::<Vec<_>>());
        assert_eq!(uarts.len(), 3);

        // 음성 P1A/P2: 인용부호 문장과 본문 자기인용은 가짜 조가 아니다.
        let cites = "[본문]\n제1조 목적\n목적을 정한다.\n제2조 적용\n제3조 「파리협정」에 따른 의무를 이행한다.\n제3조 본문의 규정은 연안선에 적용하지 아니한다.\n제3조 절차\n절차를 따른다.\n제4조 효력\n효력을 가진다.\n[/본문]";
        let (carts, ccontig) = parse_trty_articles(cites);
        assert!(ccontig, "인용 문장이 가짜 조가 되면 안 됨: {:?}", carts.iter().map(|a| &a.code).collect::<Vec<_>>());
        assert_eq!(carts.iter().map(|a| a.code.clone()).collect::<Vec<_>>(),
            vec![Int::Small(1000), Int::Small(2000), Int::Small(3000), Int::Small(4000)]);
        assert!(carts[1].text.contains("의무를 이행한다"));
        assert!(carts[1].text.contains("본문의 규정은"));

        // NB-2: 1음절 괄호 제목은 항 표지가 아니다.
        let para = "[본문]\n제1조 목적\n목적을 정한다.\n제2조(세) 조세를 부과한다.\n제3조 효력\n효력을 가진다.\n[/본문]";
        let (parts, pcontig) = parse_trty_articles(para);
        assert!(pcontig);
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[1].code, Int::Small(2000));
        assert_eq!(parts[1].text, "조세를 부과한다.");

        // NB-1: 무제목 문맥 기대 번호 인용부호 인용 문장은 가짜 조가 아니다.
        let untitled_cite = "[본문]\n제1조  이 협정은 협력에 관하여 정한다.\n제2조 「파리협정」에 따라 의무를 이행한다.\n제2조  각 체약국은 대표를 파견한다.\n제3조  이 협정은 발효한다.\n[/본문]";
        let (narts, ncontig) = parse_trty_articles(untitled_cite);
        assert!(ncontig, "무제목 인용 문장 오승격: {:?}", narts.iter().map(|a| &a.code).collect::<Vec<_>>());
        assert_eq!(narts.len(), 3);
        assert!(narts[0].text.contains("의무를 이행한다"));
        assert!(narts[1].text.contains("대표를 파견한다"));
    }

    #[test]
    fn test_trty_article_4116_comma_fragment_chain_inv10() {
        // PR #56 BLK 잔여 `4116` (18->0): 제1조 첫 본문 줄이 쉼표로 끝나는
        // 조각이면 표제가 아니다. 표제로 판정하면 제1조가 제목 있는 조로
        // 오인되어 무제목 문맥이 깨지고, 제2조의 `제M조…` 인용 조건문
        // 구제(Ambiguous)와 이어지는 제3조 붙여쓰기 조 머리까지 연쇄
        // 탈락해 조문 구조 전체가 소실된다 (INV-10 양성 대조).
        let comma = "[본문]\n제1조  이 협정의 적용에 있어서,\n각 체약국은 이 협정의 규정을 준수한다.\n제2조  제1조의 규정에 따른 조건이 충족되는 경우에는 각 체약국은 필요한 조치를 취한다.\n제3조각 체약국은, 정의를 적용함에 있어서 이 협정의 규정을 적용한다.\n제4조  효력\n이 협정은 서명일부터 발효한다.\n[/본문]";
        let (arts, contiguous) = parse_trty_articles(comma);
        assert!(
            contiguous,
            "쉼표 조각 때문에 4116형 조문이 연쇄 탈락하면 안 됨: {:?}",
            arts.iter().map(|a| &a.code).collect::<Vec<_>>()
        );
        assert_eq!(
            arts.iter().map(|a| a.code.clone()).collect::<Vec<_>>(),
            vec![Int::Small(1000), Int::Small(2000), Int::Small(3000), Int::Small(4000)]
        );
        assert!(arts[0].title.is_empty(), "쉼표 종결 조각은 표제가 아니다: {}", arts[0].title);
        assert!(
            arts[0].text.contains("이 협정의 적용에 있어서,"),
            "제1조 본문 조각이 남아야 함: {}",
            arts[0].text
        );

        // 세미콜론 종결 조각도 표제가 아니다 (같은 연쇄).
        let semi = "[본문]\n제1조  이 협정의 적용에 있어서;\n각 체약국은 이 협정의 규정을 준수한다.\n제2조  제1조의 규정에 따른 조건이 충족되는 경우에는 각 체약국은 필요한 조치를 취한다.\n제3조각 체약국은, 정의를 적용함에 있어서 이 협정의 규정을 적용한다.\n제4조  효력\n이 협정은 서명일부터 발효한다.\n[/본문]";
        let (sarts, scontig) = parse_trty_articles(semi);
        assert!(
            scontig,
            "세미콜론 조각 때문에 4116형 조문이 연쇄 탈락하면 안 됨: {:?}",
            sarts.iter().map(|a| &a.code).collect::<Vec<_>>()
        );
        assert_eq!(sarts.len(), 4);
        assert!(sarts[0].title.is_empty(), "세미콜론 종결 조각은 표제가 아니다: {}", sarts[0].title);

        // 음성 대조 (INV-10): 제1조가 실제 표제를 가진 문맥에서는 같은
        // `제2조 제1조의 …한다.` 줄이 인용 조건문으로 구제되어 가짜 조가
        // 되면 안 되고, 뒤의 실제 제2조 머리가 인정되어야 한다.
        let negative = "[본문]\n제1조 목적\n이 협정은 협력을 목적으로 한다.\n제2조 제1조의 규정에 따른 조건이 충족되는 경우에는 조치를 취한다.\n제2조 절차\n절차를 정한다.\n제3조 효력\n효력을 가진다.\n[/본문]";
        let (narts, ncontig) = parse_trty_articles(negative);
        assert!(
            ncontig,
            "음성 대조 조문 연속성: {:?}",
            narts.iter().map(|a| &a.code).collect::<Vec<_>>()
        );
        assert_eq!(narts.len(), 3);
        assert!(
            narts[0].text.contains("제1조의 규정에 따른 조건"),
            "인용 조건문이 제1조 본문에 남아야 함: {}",
            narts[0].text
        );
        assert_eq!(narts[1].code, Int::Small(2000));
    }

    #[test]
    fn test_parse_doc_xml_list_fallback_for_non_catalog_kinds() {
        let dir = std::env::temp_dir().join(format!("klaw_kdocs_listfb_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("p001.xml");
        std::fs::write(
            &p,
            "<FtcSearch><totalCnt>1</totalCnt><page>1</page><ftc><결정문일련번호>99</결정문일련번호><사건명>부당지원 사건</사건명><사건번호>2026-1</사건번호></ftc></FtcSearch>",
        )
        .unwrap();
        let law = parse_doc_xml(p.to_str().unwrap(), "ftc")
            .unwrap()
            .expect("ftc list/*.xml 폴백 파싱 성공해야 함 (#537)");
        assert_eq!(law.articles.len(), 1);
        assert!(law.articles[0].paras[0].text.contains("부당지원 사건"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_old_ver_regex_rejects_ordinary_words_and_accepts_old_law() {
        let r = &rx().old_ver;
        // 일반 어휘(`구체적인`, `구분`, `구성`, `구청장`) 오탐 방지 (#551)
        assert!(!r.is_match("구체적인 기준은 대통령령으로 정한다."));
        assert!(!r.is_match("구분하여 관리한다."));
        assert!(!r.is_match("구청장이 허가한다."));
        assert!(!r.is_match("구성원은 의결에 참여한다."));
        // 실제 구법 표기는 계속 탐지 (붙여 쓴 구시행령·구시행규칙·구조례·구규칙 포함, #631)
        assert!(r.is_match("구 「건축법」 제3조"));
        assert!(r.is_match("구 건축법 제3조"));
        assert!(r.is_match("구(舊) 소득세법 시행령"));
        assert!(r.is_match("개정 전의 법률"));
        assert!(r.is_match("구시행령 제3조"));
        assert!(r.is_match("구시행규칙 제5조"));
        assert!(r.is_match("구조례 제4조"));
        assert!(r.is_match("구규칙에 따라"));
        assert!(!r.is_match("구조물 안전 기준"));
        assert!(!r.is_match("자치구 조례 제3조"));
    }

    #[test]
    fn test_kdocs_child_tags_expc_alias_and_jumun_boundaries_580() {
        let dir = std::env::temp_dir().join(format!("klaw_kdocs_580_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1) 판례 <판결요지> 내부 <br/> 및 <span> 뒤 텍스트가 소실되면 안 됨
        let prec_p = dir.join("prec_child.xml");
        std::fs::write(
            &prec_p,
            "<PrecService><판례정보일련번호>5801</판례정보일련번호><사건번호>2025다5801</사건번호><선고일자>20250101</선고일자><판결요지>「건축법」 제11조제1항에 따라 허가를 받아야 한다.<br/>「건축법」 제14조제2항에 따라 신고하여야 한다.<span>「건축법」 제15조를 적용한다.</span></판결요지><판례내용>주문: 상고를 기각한다.\n이유: 상고이유를 본다.</판례내용></PrecService>",
        )
        .unwrap();
        let prec = parse_doc_xml(prec_p.to_str().unwrap(), "prec").unwrap().unwrap();
        let joined: String = prec
            .articles
            .iter()
            .flat_map(|a| a.paras.iter().map(|p| p.text.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("제11조제1항"), "앞부분 누락: {joined}");
        assert!(joined.contains("제14조제2항"), "<br/> 뒤 텍스트 소실 (#580): {joined}");
        assert!(joined.contains("제15조"), "<span> 안 텍스트 소실 (#580): {joined}");
        assert!(joined.contains("상고를 기각한다"), "주문:/이유: 구간 추출 실패 (#580): {joined}");

        // 2) 【주문】만 있고 【이유】가 없으면 주문(1*SEC, no_sem=false)으로 전문 본문이 유입되는 것을 막고
        //    noOrder=1 을 기록한 뒤 전문(20*SEC, no_sem=true) 섹션으로만 보존한다 (#580, #3).
        let no_reason_p = dir.join("prec_no_reason.xml");
        std::fs::write(
            &no_reason_p,
            "<PrecService><판례정보일련번호>5802</판례정보일련번호><사건번호>2025다5802</사건번호><선고일자>20250101</선고일자><판례내용>【주문】\n상고를 기각한다.\n당사자 사실관계 본문</판례내용></PrecService>",
        )
        .unwrap();
        let no_reason = parse_doc_xml(no_reason_p.to_str().unwrap(), "prec").unwrap().unwrap();
        assert_eq!(no_reason.doc_stats.as_ref().and_then(|s| s.get("noOrder")).copied(), Some(1));
        assert!(!no_reason.articles.iter().any(|a| a.code == Int::Small(SEC) || !a.no_sem));
        assert_eq!(no_reason.articles.len(), 1);
        assert_eq!(no_reason.articles[0].code, Int::Small(20 * SEC));
        assert!(no_reason.articles[0].no_sem);

        // 3) 해석례 <질의요지>의 약칭 정의가 alias_text로 전달되고 <회답>의 <span> 내부 텍스트도 보존
        let expc_p = dir.join("expc_alias.xml");
        std::fs::write(
            &expc_p,
            "<ExpcService><법령해석례일련번호>5803</법령해석례일련번호><안건번호>25-0001</안건번호><해석일자>20250201</해석일자><질의요지>「건축법」(이하 “기준법”이라 한다) 제11조와 관련하여 문의한다.</질의요지><회답>기준법 제14조에 따라 신고하여야 한다.<span>기준법 제15조를 따른다.</span></회답></ExpcService>",
        )
        .unwrap();
        let expc = parse_doc_xml(expc_p.to_str().unwrap(), "expc").unwrap().unwrap();
        assert!(
            expc.alias_text.as_deref().is_some_and(|t| t.contains("기준법")),
            "질의요지 약칭이 alias_text로 전달되어야 함 (#580): {:?}",
            expc.alias_text
        );
        let ans = &expc.articles[0].paras[0].text;
        assert!(ans.contains("제14조") && ans.contains("제15조"), "<span> 내부 텍스트 소실: {ans}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_103_no_sem_paras_only_reason_and_fulltext_inv10() {
        // klaw-verify#103 INV-05/INV-10: 이유·전문만 no_sem_paras=true(항 전체 제외),
        // 별표·서식·부록·주문은 no_sem 여부와 무관하게 false(항 분석 유지).
        for (sec, want) in [
            ("이유", true),
            ("전문", true),
            ("별표", false),
            ("서식", false),
            ("부록", false),
            ("주문", false),
        ] {
            let art = make_section(sec, vec!["임대인은 보증금을 반환하여야 한다.".into()], 0, String::new(), want);
            assert_eq!(art.no_sem_paras, want, "{sec} no_sem_paras");
            let json = serde_json::to_value(&art).unwrap();
            if want {
                assert_eq!(json.get("no_sem_paras"), Some(&serde_json::Value::Bool(true)), "{sec} 직렬화");
            } else {
                assert!(json.get("no_sem_paras").is_none(), "{sec} false는 생략돼 구 소비자 호환 유지");
            }
        }
        // 음성 대조: 별표는 no_sem=true여도 항 제외 표시가 없어야 한다.
        let annex = make_section("별표", vec!["사업자는 기준을 준수하여야 한다.".into()], 1000, "기준표".into(), true);
        assert!(annex.no_sem && !annex.no_sem_paras);
    }

    #[test]
    fn test_m2_sec19_reason_sec20_fulltext_no_sem_and_oldver_inv10() {
        // M2-S2 (ingest#3): sec 19(이유)·sec 20(전문) 보존, no_sem=true(INV-05 dissent 격리),
        // empty/dup/noOrder/old_ver 양성·음성 대조.
        assert_eq!(sec_code("이유"), 19);
        assert_eq!(sec_code("전문"), 20);
        assert_eq!(sec_name_of(19), "이유");
        assert_eq!(sec_name_of(20), "전문");
        assert!(19 * SEC <= i64::from(i32::MAX));
        assert!(20 * SEC <= i64::from(i32::MAX));
        assert_eq!(crate::ast_v1::format_art_code(&Int::Small(19 * SEC)), "이유");
        assert_eq!(crate::ast_v1::format_art_code(&Int::Small(20 * SEC)), "전문");

        let dir = std::env::temp_dir().join(format!("klaw_kdocs_m2s2_inv10_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let codes_of = |law: &Law| -> Vec<Int> { law.articles.iter().map(|a| a.code.clone()).collect() };

        // 1) Positive: prec·detc post-jumun_end -> 19*SEC(no_sem=true) + INV-05 반대의견 구법 언급 격리
        let detc_p = dir.join("detc_m2s2.xml");
        std::fs::write(
            &detc_p,
            "<DetcService><헌재결정례일련번호>1901</헌재결정례일련번호><사건번호>2025헌마1901</사건번호><종국일자>20250301</종국일자><판시사항>「민법」 제618조의 기본권 침해 여부</판시사항><결정요지>국가는 기본권을 보장하여야 한다.</결정요지><전문>【주 문】\n이 사건 심판청구를 기각한다.\n【이 유】\n1. 적법요건에 관한 판단\n청구인은 기본권 침해 가능성을 소명하여야 합니다.\n2. 재판관 갑의 반대의견\n구 「사립학교법」(1997. 1. 13. 법률 제5274호로 개정되기 전의 것)과 비교할 때 위헌이다.</전문><참조조문>「민법」 제618조</참조조문></DetcService>",
        )
        .unwrap();
        let detc = parse_doc_xml(detc_p.to_str().unwrap(), "detc").unwrap().unwrap();
        assert_eq!(
            codes_of(&detc),
            vec![
                Int::Small(18 * SEC),
                Int::Small(3 * SEC),
                Int::Small(SEC),
                Int::Small(19 * SEC),
            ]
        );
        assert!(!detc.articles[0].no_sem);
        assert!(!detc.articles[1].no_sem);
        assert!(!detc.articles[2].no_sem);
        assert!(detc.articles[3].no_sem, "이유(19*SEC)는 INV-05 dissent 격리를 위해 no_sem=true 여야 한다");
        assert!(detc.articles[3].paras.iter().any(|p| p.text.contains("소명하여야 한다.")));
        assert!(!detc.doc_stats.as_ref().unwrap().contains_key("skipped:전문"));
        // INV-05: 반대의견(no_sem=true)에만 있는 구법 언급이 현행 결정요지·주문을 old_version=true 로 오염시키지 않는다.
        assert_eq!(detc.old_version, Some(false));
        assert!(detc.fams.as_ref().unwrap().iter().any(|f| f.contains("사립학교법")));
        let detc_ast = crate::ast_v1::law_to_ast_v1(&detc, None).unwrap();
        assert!(detc_ast
            .units
            .iter()
            .filter(|u| u.coord.1 != "이유")
            .all(|u| u.envelope.norm_semantic_enabled));
        assert!(detc_ast
            .units
            .iter()
            .filter(|u| u.coord.1 == "이유")
            .all(|u| !u.envelope.norm_semantic_enabled));

        // 2) Positive: expc·decc(및 *CgmExpc·*SpecialDecc) <이유> -> 19*SEC(no_sem=true), skipped:이유 미집계
        let expc_p = dir.join("expc_m2s2.xml");
        std::fs::write(
            &expc_p,
            "<ExpcService><법령해석례일련번호>1902</법령해석례일련번호><안건번호>25-1902</안건번호><해석일자>20250302</해석일자><회답>신청인은 서류를 제출하여야 합니다.</회답><이유>「건축법」 제11조의 입법 취지상 제출 의무가 인정됩니다.</이유><질의요지>서류 제출 여부</질의요지></ExpcService>",
        )
        .unwrap();
        let expc = parse_doc_xml(expc_p.to_str().unwrap(), "expc").unwrap().unwrap();
        assert_eq!(codes_of(&expc), vec![Int::Small(5 * SEC), Int::Small(19 * SEC)]);
        assert!(!expc.articles[0].no_sem);
        assert!(expc.articles[1].no_sem);
        assert!(!expc.doc_stats.as_ref().unwrap().contains_key("skipped:이유"));

        let decc_p = dir.join("decc_m2s2.xml");
        std::fs::write(
            &decc_p,
            "<DeccService><행정심판례일련번호>1903</행정심판례일련번호><사건번호>2025-1903</사건번호><의결일자>20250303</의결일자><재결요지>처분청은 처분을 취소하여야 한다.</재결요지><주문>피청구인의 처분을 취소한다.</주문><이유>이 사건 처분은 비례원칙에 위배된다.</이유></DeccService>",
        )
        .unwrap();
        let decc = parse_doc_xml(decc_p.to_str().unwrap(), "decc").unwrap().unwrap();
        assert_eq!(
            codes_of(&decc),
            vec![Int::Small(4 * SEC), Int::Small(SEC), Int::Small(19 * SEC)]
        );
        assert!(decc.articles[2].no_sem);
        assert!(!decc.doc_stats.as_ref().unwrap().contains_key("skipped:이유"));

        // 3) noOrder -> 20*SEC(전문, no_sem=true) + 빈 요지 판례 생존 회귀
        let no_order_p = dir.join("prec_noorder_m2s2.xml");
        std::fs::write(
            &no_order_p,
            "<PrecService><판례정보일련번호>1904</판례정보일련번호><사건번호>2025다1904</사건번호><선고일자>20250304</선고일자><판시사항></판시사항><판결요지></판결요지><판례내용>상고를 기각하고 상고비용은 패소자가 부담합니다.</판례내용></PrecService>",
        )
        .unwrap();
        let no_order = parse_doc_xml(no_order_p.to_str().unwrap(), "prec").unwrap().unwrap();
        assert_eq!(codes_of(&no_order), vec![Int::Small(20 * SEC)]);
        assert!(no_order.articles[0].no_sem);
        assert_eq!(no_order.doc_stats.as_ref().unwrap().get("noOrder").copied(), Some(1));
        assert!(!no_order.doc_stats.as_ref().unwrap().contains_key("emptyBody"));
        assert!(!no_order.doc_stats.as_ref().unwrap().contains_key("skipped:판례내용"));
        let no_order_ast = crate::ast_v1::law_to_ast_v1(&no_order, None).unwrap();
        assert_eq!(no_order_ast.units[0].coord.1, "전문");
        assert!(!no_order_ast.units[0].envelope.norm_semantic_enabled);

        // 4) Empty & Dup 음성 대조: 빈 이유/공백 전문은 섹션 미방출, 요지/회답과 동일 텍스트 이유는 중복 미방출
        let empty_reason_p = dir.join("prec_empty_reason.xml");
        std::fs::write(
            &empty_reason_p,
            "<PrecService><판례정보일련번호>1905</판례정보일련번호><사건번호>2025다1905</사건번호><선고일자>20250305</선고일자><판시사항></판시사항><판결요지></판결요지><판례내용>【주 문】\n상고를 기각한다.\n【이 유】\n   ---   </판례내용></PrecService>",
        )
        .unwrap();
        let empty_reason = parse_doc_xml(empty_reason_p.to_str().unwrap(), "prec").unwrap().unwrap();
        assert_eq!(codes_of(&empty_reason), vec![Int::Small(SEC)]);

        let dup_reason_p = dir.join("prec_dup_reason.xml");
        std::fs::write(
            &dup_reason_p,
            "<PrecService><판례정보일련번호>1906</판례정보일련번호><사건번호>2025다1906</사건번호><선고일자>20250306</선고일자><판결요지>임대인은 보증금을 반환하여야 한다.</판결요지><판례내용>【주 문】\n상고를 기각한다.\n【이 유】\n임대인은 보증금을 반환하여야 합니다.</판례내용></PrecService>",
        )
        .unwrap();
        let dup_reason = parse_doc_xml(dup_reason_p.to_str().unwrap(), "prec").unwrap().unwrap();
        assert_eq!(codes_of(&dup_reason), vec![Int::Small(2 * SEC), Int::Small(SEC)]);

        let dup_expc_p = dir.join("expc_dup_reason.xml");
        std::fs::write(
            &dup_expc_p,
            "<ExpcService><법령해석례일련번호>1907</법령해석례일련번호><안건번호>25-1907</안건번호><해석일자>20250307</해석일자><회답>신청인은 서류를 제출하여야 한다.</회답><이유>신청인은 서류를 제출하여야 합니다.</이유></ExpcService>",
        )
        .unwrap();
        let dup_expc = parse_doc_xml(dup_expc_p.to_str().unwrap(), "expc").unwrap().unwrap();
        assert_eq!(codes_of(&dup_expc), vec![Int::Small(5 * SEC)]);

        // 5) old_ver 양성·음성 대조: 요지/참조조문의 실제 구법은 old_version=Some(true), 줄바꿈 경계 거짓 결합은 차단
        let old_pos_p = dir.join("prec_old_pos.xml");
        std::fs::write(
            &old_pos_p,
            "<PrecService><판례정보일련번호>1908</판례정보일련번호><사건번호>2025다1908</사건번호><선고일자>20250308</선고일자><판결요지>구 「건축법」 제11조에 따른 허가 대상이다.</판결요지></PrecService>",
        )
        .unwrap();
        let old_pos = parse_doc_xml(old_pos_p.to_str().unwrap(), "prec").unwrap().unwrap();
        assert_eq!(old_pos.old_version, Some(true));
        // re_old_ver 6개 대안(alt1~alt6) 전수 개행 경계 음성 대조 + 블록 경계 end-to-end 검증
        for neg_nl in [
            "제1구\n「건축법」 제3조를 준수한다.",            // alt1: 구[ \t]*[「｢]
            "제1구\n(舊) 표기 정리",                           // alt2: 구[ \t]*\(舊\)
            "구 (舊)\n건축법 제3조를 준수한다.",               // alt1/alt2: \(舊\)[ \t]*
            "별표 (구)\n건축법 제3조를 준수한다.",             // alt3: \(구\)[ \t]*
            "별표 (구) 「\n건축법」 제3조를 준수한다.",        // alt1/alt3: [「｢][ \t]*
            "제1구\n건축법은 현행 기준이다.",                  // alt4: 구[ \t]+...법[은...]
            "사업자는 구 건물 철거\n건축법 제3조를 준수한다.", // alt5: 구[ \t]+[... \t]{1,40}?
            "제1구\n소송촉진 등에 관한 특례법 제3조",          // alt5: 구[ \t]+ 선두 개행
            "제1구\n법 제3조를 준수한다.",                     // alt6: 구[ \t]*법 제N조
            "제1구\n시행령 제3조를 준수한다.",                 // alt6: 구[ \t]*시행령 제N조
        ] {
            assert!(
                !rx().old_ver.is_match(neg_nl),
                "개행 경계 거짓 양성 발생: {neg_nl:?}"
            );
        }
        let old_neg_nl_p = dir.join("prec_old_neg_nl.xml");
        std::fs::write(
            &old_neg_nl_p,
            "<PrecService><판례정보일련번호>1909</판례정보일련번호><사건번호>2025다1909</사건번호><선고일자>20250309</선고일자><판결요지>[1] 사업 구역은 제1구\n[2] 「건축법」 제11조에 따른 현행 허가 대상이다.</판결요지><참조조문>제1구\n건축법 제11조, 시행령 제3조</참조조문></PrecService>",
        )
        .unwrap();
        let old_neg_nl = parse_doc_xml(old_neg_nl_p.to_str().unwrap(), "prec").unwrap().unwrap();
        assert_eq!(old_neg_nl.old_version, Some(false));
        assert!(rx().old_ver.is_match("구 「소송촉진 등에 관한 특례법」 제3조"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_m2_decision_reason_section_remaining_kinds_inv10() {
        // M2 다음 슬라이스 (ingest#3): prec·detc·expc·decc(#44) 뒤에도 <이유>를
        // skip 통계로 버리던 결정례 8종의 이유를 sec 19(no_sem·no_sem_paras)로 보존한다.
        // nhrck <결정례전문>은 주문·이유를 다시 담은 전문이라 중복 방출을 피해 이번
        // 슬라이스에서는 skip을 유지한다.
        let dir = std::env::temp_dir().join(format!("klaw_kdocs_m2_decision_reason_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let codes_of = |law: &Law| -> Vec<Int> { law.articles.iter().map(|a| a.code.clone()).collect() };
        // 이유에만 구법 언급을 둔다: 활성 섹션이 있으면 old_version을 오염시키면 안 된다(INV-05).
        let reason = "구 「건축법」 제11조와 비교하여도 이 사건 처분은 위법하다.";
        let cases: [(&str, String, Vec<Int>); 8] = [
            ("acr", format!("<AcrService><결정문일련번호>3101</결정문일련번호><의안번호>제2025-1호</의안번호><의결일>20250301</의결일><결정요지>행정청은 처분을 취소하여야 한다.</결정요지><주문>처분을 취소할 것을 권고한다.</주문><이유>{reason}</이유><별지>첨부 목록이다.</별지></AcrService>"), vec![Int::Small(3 * SEC), Int::Small(SEC), Int::Small(19 * SEC)]),
            ("ppc", format!("<PpcService><결정문일련번호>3102</결정문일련번호><안건번호>2025-3102</안건번호><의결일자>20250302</의결일자><결정요지>기관은 정보를 공개하여야 한다.</결정요지><주문>정보를 공개할 것을 권고한다.</주문><이유>{reason}</이유><배경>사건의 배경이다.</배경></PpcService>"), vec![Int::Small(3 * SEC), Int::Small(SEC), Int::Small(19 * SEC)]),
            ("ecc", format!("<EccService><결정문일련번호>3103</결정문일련번호><의결번호>2025-3103</의결번호><의결일자>20250303</의결일자><주문>신청을 기각한다.</주문><이유>{reason}</이유><당사자주장>신청인의 주장이다.</당사자주장></EccService>"), vec![Int::Small(SEC), Int::Small(19 * SEC)]),
            ("eiac", format!("<EiacService><결정문일련번호>3104</결정문일련번호><사건번호>2025-3104</사건번호><의결일자>20250304</의결일자><개요>사업자는 보상금을 지급하여야 한다.</개요><주문>보상금을 지급한다.</주문><이유>{reason}</이유><청구취지>보상금 지급을 구한다.</청구취지></EiacService>"), vec![Int::Small(4 * SEC), Int::Small(SEC), Int::Small(19 * SEC)]),
            ("ftc", format!("<FtcService><결정문일련번호>3105</결정문일련번호><사건번호>2025-3105</사건번호><의결일자>20250305</의결일자><주문>시정명령을 한다.</주문><이유>{reason}</이유><결정요지>요지 문장이다.</결정요지></FtcService>"), vec![Int::Small(SEC), Int::Small(19 * SEC)]),
            ("iaciac", format!("<IaciacService><결정문일련번호>3106</결정문일련번호><사건번호>2025-3106</사건번호><의결일자>20250306</의결일자><쟁점>사업자는 배상하여야 한다.</쟁점><주문>배상금을 지급한다.</주문><이유>{reason}</이유><청구취지>배상을 구한다.</청구취지></IaciacService>"), vec![Int::Small(4 * SEC), Int::Small(SEC), Int::Small(19 * SEC)]),
            ("kcc", format!("<KccService><결정문일련번호>3107</결정문일련번호><사건번호>2025-3107</사건번호><의결일자>20250307</의결일자><주문>심의 결과를 통보한다.</주문><이유>{reason}</이유></KccService>"), vec![Int::Small(SEC), Int::Small(19 * SEC)]),
            ("nhrck", format!("<NhrckService><결정문일련번호>3108</결정문일련번호><사건번호>25진정3108</사건번호><의결일자>20250308</의결일자><판단요지>기관은 재발방지대책을 마련하여야 한다.</판단요지><주문>재발방지대책을 마련할 것을 권고한다.</주문><이유>{reason}</이유><결정례전문>주문과 이유를 모두 담은 전문이다.</결정례전문></NhrckService>"), vec![Int::Small(3 * SEC), Int::Small(SEC), Int::Small(19 * SEC)]),
        ];
        for (kind, xml, want) in &cases {
            let path = dir.join(format!("{kind}_reason.xml"));
            std::fs::write(&path, xml).unwrap();
            let law = parse_doc_xml(path.to_str().unwrap(), kind).unwrap().unwrap();
            assert_eq!(&codes_of(&law), want, "{kind} 이유 sec19 보존");
            let reason_art = law.articles.last().unwrap();
            assert!(reason_art.no_sem && reason_art.no_sem_paras, "{kind} 이유 no_sem/no_sem_paras");
            assert!(reason_art.paras.iter().any(|p| p.text.contains("위법하다.")), "{kind}");
            assert!(!law.doc_stats.as_ref().unwrap().contains_key("skipped:이유"), "{kind}");
            assert_eq!(law.old_version, Some(false), "{kind} 이유의 구법 언급 격리(INV-05)");
        }
        // 음성 대조 1: skip 유지 태그는 여전히 통계로만 남는다(결정례전문·별지·배경·당사자주장·청구취지·결정요지(ftc)).
        for (kind, tag) in [("acr", "별지"), ("ppc", "배경"), ("ecc", "당사자주장"), ("eiac", "청구취지"), ("ftc", "결정요지"), ("iaciac", "청구취지"), ("nhrck", "결정례전문")] {
            let path = dir.join(format!("{kind}_reason.xml"));
            let law = parse_doc_xml(path.to_str().unwrap(), kind).unwrap().unwrap();
            assert_eq!(law.doc_stats.as_ref().unwrap().get(&format!("skipped:{tag}")).copied(), Some(1), "{kind} {tag} skip 유지");
        }
        // 음성 대조 2: 빈 이유·주문과 동일 텍스트 이유는 sec19를 만들지 않는다.
        let empty_p = dir.join("kcc_empty_reason.xml");
        std::fs::write(&empty_p, "<KccService><결정문일련번호>3117</결정문일련번호><사건번호>2025-3117</사건번호><의결일자>20250317</의결일자><주문>심의 결과를 통보한다.</주문><이유>   </이유></KccService>").unwrap();
        let empty = parse_doc_xml(empty_p.to_str().unwrap(), "kcc").unwrap().unwrap();
        assert_eq!(codes_of(&empty), vec![Int::Small(SEC)]);
        let dup_p = dir.join("acr_dup_reason.xml");
        std::fs::write(&dup_p, "<AcrService><결정문일련번호>3118</결정문일련번호><의안번호>제2025-18호</의안번호><의결일>20250318</의결일><결정요지>행정청은 처분을 취소하여야 한다.</결정요지><주문>처분을 취소할 것을 권고한다.</주문><이유>처분을 취소할 것을 권고한다.</이유></AcrService>").unwrap();
        let dup = parse_doc_xml(dup_p.to_str().unwrap(), "acr").unwrap().unwrap();
        assert_eq!(codes_of(&dup), vec![Int::Small(3 * SEC), Int::Small(SEC)]);
        // 양성 대조: 이유만 있는 문서는 emptyBody가 아니라 sec19로 생존하고,
        // 활성 섹션이 없으므로 구법 언급이 old_version에 반영되는 기존 폴백을 유지한다.
        let only_p = dir.join("ecc_reason_only.xml");
        std::fs::write(&only_p, format!("<EccService><결정문일련번호>3119</결정문일련번호><의결번호>2025-3119</의결번호><의결일자>20250319</의결일자><이유>{reason}</이유></EccService>")).unwrap();
        let only = parse_doc_xml(only_p.to_str().unwrap(), "ecc").unwrap().unwrap();
        assert_eq!(codes_of(&only), vec![Int::Small(19 * SEC)]);
        assert!(!only.doc_stats.as_ref().unwrap().contains_key("emptyBody"));
        assert_eq!(only.old_version, Some(true));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn test_m2_clean_case_blocks_header_drop_stats_inv10() {
        // ingest#78 valid NB-1 후속 (#3): clean_case_blocks가 비규범 사건표·당사자·주소 헤더 블록을
        // 제거할 때 침묵 삭제하지 않고 doc_stats["cleanedHeader"]에 제거된 블록 수를 기록한다(INV-02/05/10).
        let dir = std::env::temp_dir().join(format!(
            "klaw_kdocs_m2_cleaned_header_stats_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let codes_of = |law: &Law| -> Vec<Int> {
            law.articles.iter().map(|a| a.code.clone()).collect()
        };

        // 1) 양성 대조 P5a (eiac·iaciac·decc): 술어 종결 없는 decc 헤더 단독 <이유>는
        //    sec 19를 오염시키지 않되 cleanedHeader 카운터로 명시 집계된다.
        let eiac_p5a = dir.join("eiac_p5a.xml");
        std::fs::write(
            &eiac_p5a,
            "<EiacService><결정문일련번호>3201</결정문일련번호><사건번호>2025-3201</사건번호><의결일자>20250304</의결일자><주문>보상금을 지급한다.</주문><이유>사건명 보상금 사건</이유></EiacService>",
        )
        .unwrap();
        let eiac = parse_doc_xml(eiac_p5a.to_str().unwrap(), "eiac").unwrap().unwrap();
        assert_eq!(codes_of(&eiac), vec![Int::Small(SEC)]);
        assert_eq!(
            eiac.doc_stats.as_ref().unwrap().get("cleanedHeader").copied(),
            Some(1),
            "P5a: eiac 헤더 단독 이유 제거 시 cleanedHeader=1 집계"
        );
        assert!(!eiac.doc_stats.as_ref().unwrap().contains_key("emptyBody"));

        let iaciac_p5a = dir.join("iaciac_p5a.xml");
        std::fs::write(
            &iaciac_p5a,
            "<IaciacService><결정문일련번호>3202</결정문일련번호><사건번호>2025-3202</사건번호><의결일자>20250306</의결일자><쟁점>사업자는 배상하여야 한다.</쟁점><주문>배상금을 지급한다.</주문><이유>사건 요양 불승인 처분 취소\n1. 사건번호 2025-3202</이유></IaciacService>",
        )
        .unwrap();
        let iaciac = parse_doc_xml(iaciac_p5a.to_str().unwrap(), "iaciac").unwrap().unwrap();
        assert_eq!(codes_of(&iaciac), vec![Int::Small(4 * SEC), Int::Small(SEC)]);
        assert_eq!(
            iaciac.doc_stats.as_ref().unwrap().get("cleanedHeader").copied(),
            Some(2),
            "iaciac 다중 헤더 블록 제거 수 정확 집계"
        );

        // 2) 양성 대조 (혼합 블록 + 당사자/주소 블록):
        //    헤더 블록은 제거·집계하고 실제 이유 문단은 sec 19(no_sem=true)로 보존한다.
        let mixed_p = dir.join("eiac_mixed.xml");
        std::fs::write(
            &mixed_p,
            "<EiacService><결정문일련번호>3203</결정문일련번호><사건번호>2025-3203</사건번호><의결일자>20250304</의결일자><주문>보상금을 지급한다.</주문><이유>1. 사건명 보상금 사건\n2. 청구인 주장\n3. 서울특별시 중구 세종대로 110\n4. 이 사건 처분은 비례원칙에 위배되어 위법하다.</이유></EiacService>",
        )
        .unwrap();
        let mixed = parse_doc_xml(mixed_p.to_str().unwrap(), "eiac").unwrap().unwrap();
        assert_eq!(codes_of(&mixed), vec![Int::Small(SEC), Int::Small(19 * SEC)]);
        assert_eq!(mixed.articles[1].paras.len(), 1);
        assert!(mixed.articles[1].paras[0].text.contains("비례원칙에 위배되어 위법하다."));
        assert!(mixed.articles[1].no_sem && mixed.articles[1].no_sem_paras);
        assert_eq!(
            mixed.doc_stats.as_ref().unwrap().get("cleanedHeader").copied(),
            Some(3),
            "사건명 + 청구인 + 주소 3개 비규범 헤더 블록 집계"
        );

        // 3) 기존 decc 정상 동작 보존 대조:
        //    재결결과 앞 머리말만 잘라내고 본문이 남은 블록은 보존(미집계)하되,
        //    재결결과/재결일자 스트립 후 본문이 비어 통째로 버려진 블록은 cleanedHeader로 집계한다.
        let decc_p = dir.join("decc_strip_vs_drop.xml");
        std::fs::write(
            &decc_p,
            "<DeccService><행정심판례일련번호>3204</행정심판례일련번호><사건번호>2025-3204</사건번호><의결일자>20250304</의결일자><재결요지>사건명 처분 취소청구 사건번호 2025-3204 재결일자 2025. 3. 4. 재결결과 기각 처분청의 처분은 적법하다.</재결요지><주문>청구를 기각한다.</주문><이유>사건명 처분 취소청구 재결결과 기각</이유></DeccService>",
        )
        .unwrap();
        let decc = parse_doc_xml(decc_p.to_str().unwrap(), "decc").unwrap().unwrap();
        assert_eq!(codes_of(&decc), vec![Int::Small(4 * SEC), Int::Small(SEC)]);
        assert_eq!(decc.articles[0].paras[0].text, "처분청의 처분은 적법하다.");
        assert_eq!(
            decc.doc_stats.as_ref().unwrap().get("cleanedHeader").copied(),
            Some(1),
            "본문이 남은 prefix strip은 제외하고, 스트립 후 빈 블록만 1건 집계"
        );

        let decc_clean_body_p = dir.join("decc_prefix_only.xml");
        std::fs::write(
            &decc_clean_body_p,
            "<DeccService><행정심판례일련번호>3205</행정심판례일련번호><사건번호>2025-3205</사건번호><의결일자>20250305</의결일자><재결요지>사건명 처분 취소청구 사건번호 2025-3205 재결일자 2025. 3. 5. 재결결과 기각 처분청의 처분은 적법하다.</재결요지><주문>청구를 기각한다.</주문><이유>이 사건 처분은 적법하다.</이유></DeccService>",
        )
        .unwrap();
        let decc_clean_body = parse_doc_xml(decc_clean_body_p.to_str().unwrap(), "decc").unwrap().unwrap();
        assert_eq!(
            codes_of(&decc_clean_body),
            vec![Int::Small(4 * SEC), Int::Small(SEC), Int::Small(19 * SEC)]
        );
        assert!(
            !decc_clean_body.doc_stats.as_ref().unwrap().contains_key("cleanedHeader"),
            "버려진 블록이 없으면 cleanedHeader 키를 만들지 않는다"
        );

        // 4) 음성 대조:
        //    (a) 사건명·청구인으로 시작하더라도 술어 종결(has_pred_end)이 있는 실제 문장은 보존되고 미집계.
        //    (b) 공백·구분선만 있는 이유는 미집계.
        //    (c) decc_clean=false 유형(acr)은 decc 헤더 패턴을 제거·집계하지 않는다.
        let pred_p = dir.join("eiac_pred_sentence.xml");
        std::fs::write(
            &pred_p,
            "<EiacService><결정문일련번호>3206</결정문일련번호><사건번호>2025-3206</사건번호><의결일자>20250306</의결일자><주문>보상금을 지급한다.</주문><이유>1. 사건명 표기 착오만으로는 이 사건 처분이 위법하다고 볼 수 없다.\n2. 청구인 역시 그 경위를 다투지 아니한다.</이유></EiacService>",
        )
        .unwrap();
        let pred = parse_doc_xml(pred_p.to_str().unwrap(), "eiac").unwrap().unwrap();
        assert_eq!(codes_of(&pred), vec![Int::Small(SEC), Int::Small(19 * SEC)]);
        assert_eq!(pred.articles[1].paras.len(), 2);
        assert!(!pred.doc_stats.as_ref().unwrap().contains_key("cleanedHeader"));

        let blank_p = dir.join("eiac_blank_reason.xml");
        std::fs::write(
            &blank_p,
            "<EiacService><결정문일련번호>3207</결정문일련번호><사건번호>2025-3207</사건번호><의결일자>20250307</의결일자><주문>보상금을 지급한다.</주문><이유>   ---   </이유></EiacService>",
        )
        .unwrap();
        let blank = parse_doc_xml(blank_p.to_str().unwrap(), "eiac").unwrap().unwrap();
        assert_eq!(codes_of(&blank), vec![Int::Small(SEC)]);
        assert!(!blank.doc_stats.as_ref().unwrap().contains_key("cleanedHeader"));

        let acr_p = dir.join("acr_non_decc_clean.xml");
        std::fs::write(
            &acr_p,
            "<AcrService><결정문일련번호>3208</결정문일련번호><의안번호>제2025-8호</의안번호><의결일>20250308</의결일><주문>처분을 취소할 것을 권고한다.</주문><이유>사건명 보상금 사건</이유></AcrService>",
        )
        .unwrap();
        let acr = parse_doc_xml(acr_p.to_str().unwrap(), "acr").unwrap().unwrap();
        assert_eq!(codes_of(&acr), vec![Int::Small(SEC), Int::Small(19 * SEC)]);
        assert_eq!(acr.articles[1].paras[0].text, "사건명 보상금 사건");
        assert!(!acr.doc_stats.as_ref().unwrap().contains_key("cleanedHeader"));

        // 5) spec.whole(detc) 이중 집계 방지 대조:
        //    (a) 주문 내 당사자 블록 제거 시 j_style_sig 보조 정규화가 중복 집계하지 않는다(1+1=2).
        //    (b) 주문이 당사자 헤더뿐이라 빈 주문이 되어 noOrder 전문 폴백으로 넘어갈 때 이중 집계하지 않는다(1).
        let detc_order_p = dir.join("detc_order_party.xml");
        std::fs::write(
            &detc_order_p,
            "<DetcService><헌재결정례일련번호>3209</헌재결정례일련번호><사건번호>2025헌마3209</사건번호><종국일자>20250309</종국일자><전문>【주 문】\n1. 이 사건 심판청구를 기각한다.\n2. 청 구 인 박 ○ 오\n【이 유】\n1. 제청법원 서울중앙지방법원\n2. 법률은 헌법에 위반되지 아니한다.</전문></DetcService>",
        )
        .unwrap();
        let detc_order = parse_doc_xml(detc_order_p.to_str().unwrap(), "detc").unwrap().unwrap();
        assert_eq!(codes_of(&detc_order), vec![Int::Small(SEC), Int::Small(19 * SEC)]);
        assert_eq!(
            detc_order.doc_stats.as_ref().unwrap().get("cleanedHeader").copied(),
            Some(2),
            "detc 주문(1)+이유(1) 당사자 블록 제거 정확히 2건 집계(j_style_sig 이중 집계 차단)"
        );

        let detc_fallback_p = dir.join("detc_noorder_party.xml");
        std::fs::write(
            &detc_fallback_p,
            "<DetcService><헌재결정례일련번호>3210</헌재결정례일련번호><사건번호>2025헌마3210</사건번호><종국일자>20250310</종국일자><전문>【주 문】\n1. 청 구 인 박 ○ 오\n【이 유】\n1. 법률은 헌법에 위반되지 아니한다.</전문></DetcService>",
        )
        .unwrap();
        let detc_fallback = parse_doc_xml(detc_fallback_p.to_str().unwrap(), "detc").unwrap().unwrap();
        assert_eq!(codes_of(&detc_fallback), vec![Int::Small(20 * SEC)]);
        assert_eq!(detc_fallback.doc_stats.as_ref().unwrap().get("noOrder").copied(), Some(1));
        assert_eq!(
            detc_fallback.doc_stats.as_ref().unwrap().get("cleanedHeader").copied(),
            Some(1),
            "빈 주문 폴백(noOrder) 시 전문 재스캔에서 당사자 블록 이중 집계 차단"
        );

        // (c) 주문은 정상이고 이유가 당사자 헤더 블록만으로 완전히 비는 경우에도 i_dropped가 누락 없이 집계된다 (NB-1 / M7).
        let detc_iyu_only_p = dir.join("detc_empty_iyu_header_only.xml");
        std::fs::write(
            &detc_iyu_only_p,
            "<DetcService><헌재결정례일련번호>3211</헌재결정례일련번호><사건번호>2025헌가3211</사건번호><종국일자>20250311</종국일자><전문>【주 문】\n1. 이 사건 심판청구를 기각한다.\n【이 유】\n1. 제청법원 서울중앙지방법원</전문></DetcService>",
        )
        .unwrap();
        let detc_iyu_only = parse_doc_xml(detc_iyu_only_p.to_str().unwrap(), "detc")
            .unwrap()
            .unwrap();
        assert_eq!(codes_of(&detc_iyu_only), vec![Int::Small(SEC)]);
        assert_eq!(
            detc_iyu_only
                .doc_stats
                .as_ref()
                .unwrap()
                .get("cleanedHeader")
                .copied(),
            Some(1),
            "detc 이유가 헤더 블록만으로 비어도 cleanedHeader=1 집계"
        );

        // (d) detc_party_tail 술어 종결 가드 양·음성 대조 (NB-3 / M19·M20):
        //     꼬리에 술어 종결이 있으면 본문 문장으로 보존하고, 술어 종결이 없으면 꼬리만 부분 스트립(미집계)한다.
        let detc_tail_pred_p = dir.join("detc_party_tail_pred_keep.xml");
        std::fs::write(
            &detc_tail_pred_p,
            "<DetcService><헌재결정례일련번호>3212</헌재결정례일련번호><사건번호>2025헌마3212</사건번호><종국일자>20250312</종국일자><전문>【주 문】\n1. 이 사건 심판청구를 기각한다. 청 구 인 홍길동은 위헌이라고 주장한다.\n【이 유】\n1. 법률은 헌법에 위반되지 아니한다.</전문></DetcService>",
        )
        .unwrap();
        let detc_tail_pred = parse_doc_xml(detc_tail_pred_p.to_str().unwrap(), "detc")
            .unwrap()
            .unwrap();
        assert_eq!(
            detc_tail_pred.articles[0].paras[0].text,
            "이 사건 심판청구를 기각한다. 청 구 인 홍길동은 위헌이라고 주장한다."
        );
        assert!(!detc_tail_pred
            .doc_stats
            .as_ref()
            .unwrap()
            .contains_key("cleanedHeader"));

        let detc_tail_strip_p = dir.join("detc_party_tail_nonpred_strip.xml");
        std::fs::write(
            &detc_tail_strip_p,
            "<DetcService><헌재결정례일련번호>3213</헌재결정례일련번호><사건번호>2025헌마3213</사건번호><종국일자>20250313</종국일자><전문>【주 문】\n1. 이 사건 심판청구를 기각한다. 청 구 인 박 ○ 오 대리인 변호사 김 창 국\n【이 유】\n1. 법률은 헌법에 위반되지 아니한다.</전문></DetcService>",
        )
        .unwrap();
        let detc_tail_strip = parse_doc_xml(detc_tail_strip_p.to_str().unwrap(), "detc")
            .unwrap()
            .unwrap();
        assert_eq!(
            detc_tail_strip.articles[0].paras[0].text,
            "이 사건 심판청구를 기각한다."
        );
        assert!(!detc_tail_strip
            .doc_stats
            .as_ref()
            .unwrap()
            .contains_key("cleanedHeader"));

        // 6) case_addr_line 20단어 상한 경계 양·음성 대조 (NB-2 / M13·M14):
        //    20단어 이하 비술어 주소 블록은 제거·집계하고, 21단어 이상 블록은 본문으로 보존·미집계한다.
        let addr_20 = "서울특별시 중구 세종대로 110 본관 2층 201호 민원실 행정팀 담당석 우편함 제1호 제2호 제3호 제4호 제5호 제6호 제7호 제8호 제9호";
        let addr_21 = "서울특별시 중구 세종대로 110 본관 2층 201호 민원실 행정팀 담당석 우편함 제1호 제2호 제3호 제4호 제5호 제6호 제7호 제8호 제9호 제10호";
        assert_eq!(addr_20.split_whitespace().count(), 20);
        assert_eq!(addr_21.split_whitespace().count(), 21);

        let addr20_p = dir.join("eiac_addr_20_drop.xml");
        std::fs::write(
            &addr20_p,
            format!(
                "<EiacService><결정문일련번호>3214</결정문일련번호><사건번호>2025-3214</사건번호><의결일자>20250314</의결일자><주문>보상금을 지급한다.</주문><이유>{addr_20}</이유></EiacService>"
            ),
        )
        .unwrap();
        let eiac_addr20 = parse_doc_xml(addr20_p.to_str().unwrap(), "eiac")
            .unwrap()
            .unwrap();
        assert_eq!(codes_of(&eiac_addr20), vec![Int::Small(SEC)]);
        assert_eq!(
            eiac_addr20
                .doc_stats
                .as_ref()
                .unwrap()
                .get("cleanedHeader")
                .copied(),
            Some(1),
            "20단어 상한 주소 블록은 제거되어 cleanedHeader=1 집계"
        );

        let addr21_p = dir.join("eiac_addr_21_keep.xml");
        std::fs::write(
            &addr21_p,
            format!(
                "<EiacService><결정문일련번호>3215</결정문일련번호><사건번호>2025-3215</사건번호><의결일자>20250315</의결일자><주문>보상금을 지급한다.</주문><이유>{addr_21}</이유></EiacService>"
            ),
        )
        .unwrap();
        let eiac_addr21 = parse_doc_xml(addr21_p.to_str().unwrap(), "eiac")
            .unwrap()
            .unwrap();
        assert_eq!(
            codes_of(&eiac_addr21),
            vec![Int::Small(SEC), Int::Small(19 * SEC)]
        );
        assert_eq!(eiac_addr21.articles[1].paras[0].text, addr_21);
        assert!(
            !eiac_addr21
                .doc_stats
                .as_ref()
                .unwrap()
                .contains_key("cleanedHeader"),
            "21단어 주소 포함 블록은 보존되고 cleanedHeader 미집계"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
