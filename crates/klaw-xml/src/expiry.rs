//! 조항별 효력 기한 (#214): `ksem/klawc.py` 의 `expiry_clauses`·`addenda`·`expiry_list` 포팅.
use crate::dom::El;
use crate::py::Int;
use crate::signals::days_in;
use crate::{artnum, d8, deleted, first, is_tag, iter_tag, text, txt, Art};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};

#[derive(Serialize)]
pub struct ExpiryTarget {
    pub art: Int,
    pub para: Int,
    pub item: Int,
    pub expires: [i64; 3],
    pub prom: [i64; 3],
    pub mark: Option<[i64; 3]>,
    pub quote: String,
}

pub struct ExpirySkipped {
    pub why: &'static str,
    pub prom: Option<[i64; 3]>,
    pub quote: String,
    pub tgt: Option<(Int, Int, Int)>,
}

impl Serialize for ExpirySkipped {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = if self.tgt.is_some() { 6 } else { 3 };
        let mut st = serializer.serialize_struct("ExpirySkipped", len)?;
        st.serialize_field("why", &self.why)?;
        st.serialize_field("prom", &self.prom)?;
        st.serialize_field("quote", &self.quote)?;
        if let Some((a, p, it)) = &self.tgt {
            st.serialize_field("art", a)?;
            st.serialize_field("para", p)?;
            st.serialize_field("item", it)?;
        }
        st.end()
    }
}

#[derive(Serialize)]
pub struct Expiry {
    pub targets: Vec<ExpiryTarget>,
    pub skipped: Vec<ExpirySkipped>,
}

impl Expiry {
    pub fn empty() -> Self {
        Self { targets: Vec::new(), skipped: Vec::new() }
    }
}

struct ExpRx {
    cand: Regex,
    sent_split: Regex,
    head: Regex,
    body: Regex,
    ref_rx: Regex,
    sep: Regex,
    mv: Regex,
    seg_date: Regex,
    add_head: Regex,
    add_other: Regex,
    add_seg: Regex,
    amend_mark: Regex,
    ymd: Regex,
    ws: Regex,
    proviso_next: Regex,
    para_item_head: Regex,
}

fn rx() -> &'static ExpRx {
    static RX: OnceLock<ExpRx> = OnceLock::new();
    RX.get_or_init(|| ExpRx {
        cand: Regex::new(r"개정\s*규정.*?일까지(?:만)?\s*(?:그\s*)?(?:효력|유효)").unwrap(),
        sent_split: Regex::new(r"다\.\s*").unwrap(),
        head: Regex::new(r"^\s*(?:제\d+조(?:의\d+)?\s*(?:\((?:[^()]|\([^()]*\))*\)|（(?:[^（）]|（[^（）]*）)*）)\s*)?(?:[①-⑳㉑-㉟㊱-㊿]\s*)?(?:다만\s*,?\s*)?").unwrap(),
        body: Regex::new(r"^(?:이\s*(?:법률|법|영|규칙|조례|훈령|예규|고시|규정|지침|령)\s*(?:의\s*)?)?(?P<list>제\d+조.*?)\s*의\s*개정\s*규정은\s*(?P<y>\d{4})년\s*(?P<m>\d{1,2})월\s*(?P<d>\d{1,2})일까지(?:만)?\s*(?:그\s*)?(?:효력을\s*(?:가진다|갖는다)|유효하다)\s*\.?\s*$").unwrap(),
        ref_rx: Regex::new(r"^(?:제(\d+)조(?:의(\d+))?)?(?:제(\d+)항)?(?:제(\d+)호(?:의(\d+))?)?").unwrap(),
        sep: Regex::new(r"^(?:및|또는|와|과|,|·|ㆍ)").unwrap(),
        mv: Regex::new(r"\[[^\[\]]*(?:에서|로)\s*이동[^\[\]]*\]").unwrap(),
        seg_date: Regex::new(r"^\s*부\s*칙\s*[<(（][^>)）]*?(\d{4})\s*\.\s*(\d{1,2})\s*\.\s*(\d{1,2})").unwrap(),
        add_head: Regex::new(r"^\s*부\s*칙\s*(?:<[^>]*>|\((?:제\s*\d|개정)[^)]*\))?\s*").unwrap(),
        add_other: Regex::new(r"^\s*부\s*칙\s*\(([^)]*)").unwrap(),
        add_seg: Regex::new(r"부\s*칙\s*[<(（]").unwrap(),
        amend_mark: Regex::new(r"[<〈＜\[〔【]\s*(?:개\s*정|신\s*설|전\s*문\s*개\s*정|본\s*조\s*신\s*설|제\s*목\s*개\s*정)([^>〉＞\]〕】]*)[>〉＞\]〕】]").unwrap(),
        ymd: Regex::new(r"(\d{4})\.\s*(\d{1,2})\.\s*(\d{1,2})").unwrap(),
        ws: Regex::new(r"\s+").unwrap(),
        proviso_next: Regex::new(r"^\s*(?:다만|단)\s*,").unwrap(),
        para_item_head: Regex::new(r"\s*(\d+)(?:의(\d+))?\.").unwrap(),
    })
}

fn is_other_addendum(s: &str) -> bool {
    let Some(c) = rx().add_other.captures(s) else { return false };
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
    true
}

fn split_after_da_dot(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut last = 0usize;
    let da_len = "다".len();
    for m in rx().sent_split.find_iter(s) {
        out.push(&s[last..m.start() + da_len]);
        last = m.end();
    }
    out.push(&s[last..]);
    out
}

fn take_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

/// 제목으로 볼 수 있는 괄호 구간만 제거한다.
///
/// 참조 목록의 괄호는 조 제목만이 아니다. `(제3호는 제외한다)`,
/// `(제37조의2에 관한 부분으로 한정한다)`, `(「법인세법」 제24조…의
/// 개정부분은 제외한다)`처럼 제외·한정·범위 자격을 담은 괄호를 지우면
/// 만료 대상이 과잉·확대 추출된다 (ingest#58 적대 리뷰 BLK-1).
/// 그래서 다음을 모두 만족하는 구간만 제목으로 보고 제거한다.
/// ① 조 참조(`제N조`, 가지번호 포함) 바로 뒤에 붙어 있고 ② `「…」` 인용을
/// 포함하되 인용 내용이 완성형 한글 음절·공백만으로 이뤄지고 법령명·
/// 하위 단위 표지나 한글 수사 조문 참조가 없으며 ③ 인용 밖
/// 나머지가 제목 토큰(의·유효기간·특례·시행·기간·등·및)의 나열뿐인
/// 짧은 구간이다. 자격 서술은 동의 표현까지 거부 목록으로 막을 수
/// 없어 제목 형태만 허용한다. 자격 괄호와 문미·문중 괄호는 원문
/// 그대로 남아 기존처럼 `unread`/`otherLaw` 보류로 떨어진다.
/// 괄호가 닫히지 않거나 여닫음 종류가 어긋나면 원문을 그대로
/// 돌려준다.
fn strip_title_paren_segments(s: &str) -> String {
    /// 인용 안에 하위 단위 지시어(`가목` 등)나 한글 수사 조문 참조
    /// (`제오십오조`)가 있으면 제목 용어가 아니라 범위 한정·타법 참조다.
    fn has_subunit_or_numeral_ref(q: &str) -> bool {
        let chars: Vec<char> = q.chars().collect();
        for w in chars.windows(2) {
            if w[1] == '목' && "가나다라마바사아자차카타파하".contains(w[0]) {
                return true;
            }
        }
        // 제 + 한글 수사 + 단위
        let mut i = 0;
        while i < chars.len() {
            if chars[i] == '제' {
                let mut j = i + 1;
                while j < chars.len() && "일이삼사오육칠팔구십백천".contains(chars[j]) {
                    j += 1;
                }
                if j > i + 1
                    && j < chars.len()
                    && "조항호목편장절관".contains(chars[j])
                {
                    return true;
                }
                i = j;
            } else {
                i += 1;
            }
        }
        false
    }

    fn is_title_segment(inner: &str) -> bool {
        if inner.chars().count() > 40 {
            return false;
        }
        // 인용 구간(「…」)의 짝 순서를 검사하고 내용을 모은다.
        // 인용 내용이 법령명 꼴이면 제목이 아니라 타법 인용이다
        // (예: (「다른시험법」의 시행 기간) — ingest#58 Round 3 BLK-1).
        const LAW_SUFFIXES: [&str; 33] = [
            "법률", "법", "령", "규칙", "조례", "규정", "지침", "고시", "훈령", "예규",
            "조약", "협정", "협약", "헌장", "의정서", "선언", "각서", "기준", "요령",
            "요강", "준칙", "세칙", "내규", "규약", "정관", "공고", "단서", "본문",
            "전단", "후단", "별표", "별지", "서식",
        ];
        let mut rest = String::new();
        let mut quoted = String::new();
        let mut in_quote = false;
        let mut quotes = 0usize;
        for ch in inner.chars() {
            match ch {
                '「' => {
                    if in_quote {
                        return false;
                    }
                    in_quote = true;
                    quotes += 1;
                    quoted.clear();
                }
                '」' => {
                    if !in_quote {
                        return false;
                    }
                    in_quote = false;
                    let q = quoted.trim();
                    // 법령명 뒤 조문까지 인용한 꼴(「다른시험법 제55조」)은
                    // 끝이 법령명 접미사가 아니어도 타법 참조다. 인용 안에
                    // 법령명 표지나 숫자가 있으면 제목 용어로 보지 않는다.
                    // 영문 표기·NFD 분해형·전각 숫자 인용도 타법 참조일 수
                    // 있어, 완성형 한글 음절과 공백만으로 된 인용만 제목
                    // 용어로 본다.
                    if q.is_empty()
                        || !q.chars()
                            .all(|c| c == ' ' || ('\u{ac00}'..='\u{d7a3}').contains(&c))
                        || LAW_SUFFIXES.iter().any(|suf| q.contains(suf))
                        || has_subunit_or_numeral_ref(q)
                    {
                        return false;
                    }
                }
                _ if in_quote => quoted.push(ch),
                _ => rest.push(ch),
            }
        }
        if in_quote || quotes == 0 {
            return false;
        }
        // 거부 목록(denylist)은 국한한다·한한다·적용하지 아니한다·이외·
        // 따른·말한다·같다 같은 동의 자격 서술을 놓친다 (ingest#58
        // 적대 리뷰 Round 2 BLK-1). 제목 형태만 허용한다: 인용 밖
        // 나머지는 공백을 빼고 아래 제목 토큰의 나열이어야 한다
        // (예: "", "의유효기간", "등"). 조사·접속으로 끝나거나 같은
        // 토큰을 반복하는 꼴은 제목이 아니다.
        const TITLE_TOKENS: [&str; 7] =
            ["유효기간", "특례", "시행", "기간", "의", "등", "및"];
        let mut rest: &str = &rest;
        let mut tokens: Vec<&str> = Vec::new();
        loop {
            rest = rest.trim_start();
            if rest.is_empty() {
                break;
            }
            match TITLE_TOKENS.iter().find(|t| rest.starts_with(**t)) {
                Some(t) => {
                    tokens.push(t);
                    rest = &rest[t.len()..];
                }
                None => return false,
            }
        }
        if matches!(tokens.last(), Some(&"의") | Some(&"및")) {
            return false;
        }
        !tokens.windows(2).any(|w| w[0] == w[1])
    }

    /// 괄호 구간 바로 앞이 조 참조(`제N조`, 가지번호 `제N조의M` 포함)인가.
    /// 제목은 조에만 붙으므로 항·호 뒤 괄호는 하위 범위 한정으로 보고
    /// 제목 자리로 인정하지 않는다. 문미·문중 괄호도 마찬가지다.
    fn preceded_by_reference(out: &str) -> bool {
        let t = out.trim_end();
        // 가지번호(의N)로 끝나면 그 앞의 조를 본다.
        let t = match t.rfind('의') {
            Some(i) if t[i + '의'.len_utf8()..].chars().all(|c| c.is_ascii_digit())
                && t[i + '의'.len_utf8()..].chars().next().is_some() =>
            {
                &t[..i]
            }
            _ => t,
        };
        // 제 + 숫자열 + 조 전체 경계를 확인한다.
        let Some(t) = t.strip_suffix('조') else {
            return false;
        };
        let digits_len = t.chars().rev().take_while(|c| c.is_ascii_digit()).count();
        if digits_len == 0 {
            return false;
        }
        let before = &t[..t.len() - digits_len];
        before.ends_with('제')
    }

    let mut out = String::with_capacity(s.len());
    let mut stack: Vec<char> = Vec::new();
    let mut segment = String::new();
    // 제목 괄호를 막 제거한 직후의 연쇄 괄호는 제목으로 보지 않는다.
    let mut just_stripped = false;
    for ch in s.chars() {
        if stack.is_empty() {
            match ch {
                '(' => {
                    stack.push(')');
                    segment.push(ch);
                }
                '（' => {
                    stack.push('）');
                    segment.push(ch);
                }
                ')' | '）' => return s.to_string(),
                _ => {
                    if !ch.is_whitespace() {
                        just_stripped = false;
                    }
                    out.push(ch);
                }
            }
            continue;
        }
        segment.push(ch);
        match ch {
            '(' => stack.push(')'),
            '（' => stack.push('）'),
            ')' | '）' => {
                if stack.pop() != Some(ch) {
                    return s.to_string();
                }
                if stack.is_empty() {
                    // segment는 여는 괄호와 닫는 괄호를 포함한다.
                    let inner: String = segment
                        .chars()
                        .skip(1)
                        .take(segment.chars().count().saturating_sub(2))
                        .collect();
                    if just_stripped
                        || !preceded_by_reference(&out)
                        || !is_title_segment(&inner)
                    {
                        out.push_str(&segment);
                        just_stripped = false;
                    } else {
                        just_stripped = true;
                    }
                    segment.clear();
                }
            }
            _ => {}
        }
    }
    if !stack.is_empty() {
        return s.to_string();
    }
    out
}

type Ref3 = (Int, Int, Int);

fn exp_ref(s: &str, i: usize, prev: Option<&Ref3>) -> Option<(Ref3, usize)> {
    let tail = &s[i..];
    let c = rx().ref_rx.captures(tail)?;
    let m0 = c.get(0)?;
    if m0.end() == 0 {
        return None;
    }
    let a = c.get(1).map(|g| g.as_str());
    let p = c.get(3).map(|g| g.as_str());
    let it = c.get(4).map(|g| g.as_str());
    let item = match it {
        Some(v) => artnum(v, c.get(5).map_or("", |g| g.as_str())).ok()?,
        None => Int::Small(0),
    };
    let end = i + m0.end();
    if let Some(av) = a {
        let ac = artnum(av, c.get(2).map_or("", |g| g.as_str())).ok()?;
        let pv = match p {
            Some(v) => crate::py::py_int(v).ok()?,
            None => Int::Small(0),
        };
        return Some(((ac, pv, item), end));
    }
    let pr = prev?;
    if (p.is_some() && pr.1.is_zero()) || (p.is_none() && pr.2.is_zero()) {
        return None;
    }
    let pv = match p {
        Some(v) => crate::py::py_int(v).ok()?,
        None => pr.1.clone(),
    };
    Some(((pr.0.clone(), pv, item), end))
}

fn ref_depth(x: &Ref3) -> u8 {
    if !x.2.is_zero() {
        3
    } else if !x.1.is_zero() {
        2
    } else {
        1
    }
}

fn same_parent(lo: &Ref3, hi: &Ref3, d: u8) -> bool {
    match d {
        1 => true,
        2 => lo.0 == hi.0,
        _ => lo.0 == hi.0 && lo.1 == hi.1,
    }
}

fn expiry_list(raw: &str) -> Option<Vec<(Ref3, Option<Ref3>)>> {
    let s = rx().ws.replace_all(raw, "");
    let s = s.as_ref();
    let mut i = 0usize;
    let mut out = Vec::new();
    let mut prev: Option<Ref3> = None;
    loop {
        let (lo, mut next_i) = exp_ref(s, i, prev.as_ref())?;
        let mut hi: Option<Ref3> = None;
        prev = Some(lo.clone());
        if s[next_i..].starts_with("부터") {
            let (h, h_end) = exp_ref(s, next_i + "부터".len(), Some(&lo))?;
            if !s[h_end..].starts_with("까지") {
                return None;
            }
            let dl = ref_depth(&lo);
            let dh = ref_depth(&h);
            if dl != dh || !same_parent(&lo, &h, dl) || !(lo < h) {
                return None;
            }
            next_i = h_end + "까지".len();
            prev = Some(h.clone());
            hi = Some(h);
        }
        out.push((lo, hi));
        if next_i == s.len() {
            return Some(out);
        }
        let m = rx().sep.find(&s[next_i..])?;
        i = next_i + m.end();
    }
}

fn exp_expand(lo: &Ref3, hi: Option<&Ref3>, arts: &[&Art]) -> Vec<Ref3> {
    let hi = hi.unwrap_or(lo);
    let mut set: BTreeSet<Ref3> = BTreeSet::new();
    if lo.1.is_zero() && lo.2.is_zero() {
        for a in arts {
            if lo.0 <= a.code && a.code <= hi.0 {
                set.insert((a.code.clone(), Int::Small(0), Int::Small(0)));
            }
        }
        return set.into_iter().collect();
    }
    let ps: Vec<(&Int, &crate::Para)> = arts
        .iter()
        .filter(|a| a.code == lo.0)
        .flat_map(|a| a.paras.iter().filter(|p| !p.deleted).map(move |p| (&a.code, p)))
        .collect();
    if lo.2.is_zero() {
        for (c, p) in ps {
            if lo.1 <= p.no && p.no <= hi.1 {
                set.insert((c.clone(), p.no.clone(), Int::Small(0)));
            }
        }
        return set.into_iter().collect();
    }
    for (c, p) in ps {
        if p.no == lo.1 {
            for it in &p.items {
                if lo.2 <= it.no && it.no <= hi.2 {
                    let stripped = rx().para_item_head.replace(&it.text, "");
                    if !deleted(&stripped) {
                        set.insert((c.clone(), p.no.clone(), it.no.clone()));
                    }
                }
            }
        }
    }
    set.into_iter().collect()
}

fn exp_marks(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for c in rx().amend_mark.captures_iter(text) {
        let full = c.get(0).unwrap().as_str();
        let compact = rx().ws.replace_all(full, "");
        // 첫 글자([<〈＜〔【]) 제거
        let mut chars = compact.chars();
        chars.next();
        let k = chars.as_str();
        if k.starts_with("제목개정") {
            continue;
        }
        let inner = c.get(1).map_or("", |g| g.as_str());
        for d in rx().ymd.captures_iter(inner) {
            let y = d.get(1).unwrap().as_str();
            let mo: i64 = d.get(2).unwrap().as_str().parse().unwrap_or(0);
            let dd: i64 = d.get(3).unwrap().as_str().parse().unwrap_or(0);
            out.push(format!("{y}{mo:02}{dd:02}"));
        }
    }
    out
}

/// 이동 표시(`[2018. 3. 20.에서 이동]` 등)에서 가장 늦은 이동 날짜만 모은다.
/// 날짜가 없는 이동 표시는 공포일과 비교할 달력 날짜가 없으므로 날짜로 세지 않는다
/// (ingest#15: `99999999`로 접으면 항상 공포일보다 미래가 되어 현재 만료 조항이 소실된다).
fn exp_move_dates(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for m in rx().mv.find_iter(text) {
        let mut ds: Vec<String> = Vec::new();
        for d in rx().ymd.captures_iter(m.as_str()) {
            let y = d.get(1).unwrap().as_str();
            let mo: i64 = d.get(2).unwrap().as_str().parse().unwrap_or(0);
            let dd: i64 = d.get(3).unwrap().as_str().parse().unwrap_or(0);
            ds.push(format!("{y}{mo:02}{dd:02}"));
        }
        if let Some(best) = ds.into_iter().max() {
            out.push(best);
        }
    }
    out
}

fn exp_last_mark(tgt: &Ref3, arts: &[&Art], notes: &BTreeMap<Int, String>) -> (String, String) {
    let (code, para, item) = tgt;
    let mut marks: Vec<String> = Vec::new();
    let mut moves: Vec<String> = Vec::new();
    let is_para_or_item = !para.is_zero() || !item.is_zero();
    let note = notes.get(code).map_or("", |s| s.as_str());
    for a in arts {
        if &a.code != code {
            continue;
        }
        let mut scope: Vec<&str> = vec![&a.text];
        if is_para_or_item {
            // 항·호 대상이면 그 항·호(와 조 제목 행)만 본다. 같은 조 다른 항의 이동·
            // 전문개정이나 조문참고자료의 개정 표지는 대상과 무관한 이력이므로
            // 대상의 moved/reamended 판정에 쓰지 않는다 (ingest#15).
            for p in &a.paras {
                if &p.no != para {
                    continue;
                }
                scope.push(&p.text);
                for it in &p.items {
                    if item.is_zero() || &it.no == item {
                        scope.push(&it.text);
                        for sb in &it.subs {
                            scope.push(&sb.text);
                        }
                    }
                }
            }
        } else {
            // 조 전체 대상(항·호 없음)이면 조 본문 각 단위와 조문참고자료를 중복 없이 한 번씩만 본다 (#99).
            // 공백 결합 문자열(`whole`)만 스캔하면 앞 단위의 미닫힘 `<제목개정 ...` 표지가
            // 뒤 단위(`항내용`·`조문참고자료`)의 실제 `<개정 ...>` 표지까지 삼켜 reamended를 놓친다.
            for p in &a.paras {
                scope.push(&p.text);
                for it in &p.items {
                    scope.push(&it.text);
                    for sb in &it.subs {
                        scope.push(&sb.text);
                    }
                }
            }
            scope.push(note);
        }
        for t in scope {
            marks.extend(exp_marks(t));
            moves.extend(exp_move_dates(t));
        }
    }
    (marks.into_iter().max().unwrap_or_default(), moves.into_iter().max().unwrap_or_default())
}

fn addenda(root: El) -> Vec<(Option<[i64; 3]>, String)> {
    let ordin = iter_tag(root, "자치법규기본정보").next().is_some();
    let mut out = Vec::new();
    for u in root.descendants() {
        if !is_tag(&u, "부칙단위") && !is_tag(&u, "부칙") {
            continue;
        }
        let mut groups: Vec<(Option<[i64; 3]>, Vec<String>)> = Vec::new();
        for c in u.children() {
            if is_tag(&c, "부칙공포일자") {
                let d = d8(c.text().unwrap_or(""));
                groups.push((d, Vec::new()));
            } else if is_tag(&c, "부칙내용") {
                if let Some(t) = text(c) {
                    if !t.is_empty() {
                        if groups.is_empty() {
                            groups.push((None, Vec::new()));
                        }
                        groups.last_mut().unwrap().1.push(t.to_string());
                    }
                }
            }
        }
        for (d, ts) in groups {
            let body = ts.join("\n");
            let segs: Vec<String> = if ordin {
                let mut starts: Vec<usize> = rx().add_seg.find_iter(&body).map(|m| m.start()).collect();
                if starts.first().copied() != Some(0) {
                    starts.insert(0, 0);
                }
                let mut v = Vec::new();
                for w in starts.windows(2) {
                    let s = &body[w[0]..w[1]];
                    if !s.trim().is_empty() {
                        v.push(s.to_string());
                    }
                }
                if let Some(&last_s) = starts.last() {
                    let s = &body[last_s..];
                    if !s.trim().is_empty() {
                        v.push(s.to_string());
                    }
                }
                v
            } else {
                vec![body]
            };
            if segs.len() == 1 {
                out.push((d, segs.into_iter().next().unwrap()));
                continue;
            }
            for x in segs {
                let sd = rx().seg_date.captures(&x).map(|c| {
                    [
                        c.get(1).unwrap().as_str().parse().unwrap_or(0),
                        c.get(2).unwrap().as_str().parse().unwrap_or(0),
                        c.get(3).unwrap().as_str().parse().unwrap_or(0),
                    ]
                });
                out.push((sd, x));
            }
        }
    }
    out
}

pub fn expiry_clauses(root: El, info: Option<El>, articles: &[Art], units: &[El]) -> Expiry {
    let arts: Vec<&Art> = articles.iter().filter(|a| !a.deleted).collect();
    let mut notes: BTreeMap<Int, String> = BTreeMap::new();
    for &u in units {
        let parts: Vec<&str> = iter_tag(u, "조문참고자료").map(|x| x.text().unwrap_or("")).collect();
        let t = parts.join(" ");
        if !t.trim().is_empty() {
            if let Ok(code) = artnum(&txt(u, "조문번호"), &txt(u, "조문가지번호")) {
                let entry = notes.entry(code).or_default();
                entry.push(' ');
                entry.push_str(&t);
            }
        }
    }
    let rewritten = if first(info, &["제개정구분", "제개정구분명"], true).contains("전부개정") {
        d8(&first(info, &["공포일자", "발령일자"], true))
    } else {
        None
    };
    let mut best: BTreeMap<Ref3, ExpiryTarget> = BTreeMap::new();
    let mut skipped: Vec<ExpirySkipped> = Vec::new();
    for (prom, body) in addenda(root) {
        if !body.contains("개정") {
            continue;
        }
        let flat = rx().ws.replace_all(body.trim(), " ");
        let other = is_other_addendum(&flat);
        let head_stripped = rx().add_head.replace(&flat, "");
        let sents = split_after_da_dot(&head_stripped);
        for (k, sent) in sents.iter().enumerate() {
            if !rx().cand.is_match(sent) {
                continue;
            }
            let hm = rx().head.find(sent).unwrap();
            let tail = &sent[hm.end()..];
            // ingest#15: 문장 안 어느 위치의 「」든 타법으로 보면 자기 법
            // 조 제목(제2조(「특례」의 유효기간))이나 참조 조 제목 괄호 안의
            // 인용만으로 만료 대상이 otherLaw로 소실된다. 제목 괄호만 제거한
            // 뒤에도 남는 인용, 즉 괄호 밖에서 참조를 지배하는 인용
            // (「다른시험법」 제55조)이나 자격 괄호 안 인용만 타법으로 본다.
            let tail_clean = strip_title_paren_segments(tail);
            // 부칙 조 제목 괄호도 같은 제목 판별을 통과한 인용만 자기 법
            // 제목으로 인정한다. 제목 자리의 타법 인용이 선절단으로
            // 사라지면 안 된다.
            let head_clean = strip_title_paren_segments(&sent[..hm.end()]);
            let m = rx().body.captures(&tail_clean);
            if other || tail_clean.contains('「') || head_clean.contains('「') {
                skipped.push(ExpirySkipped { why: "otherLaw", prom, quote: take_chars(sent.trim(), 240), tgt: None });
                continue;
            }
            let refs = m
                .as_ref()
                .and_then(|c| expiry_list(c.name("list").unwrap().as_str()));
            let Some(refs) = refs else {
                skipped.push(ExpirySkipped { why: "unread", prom, quote: take_chars(sent.trim(), 240), tgt: None });
                continue;
            };
            if k + 1 < sents.len() && rx().proviso_next.is_match(sents[k + 1]) {
                skipped.push(ExpirySkipped { why: "proviso", prom, quote: take_chars(sent.trim(), 240), tgt: None });
                continue;
            }
            let cap = m.unwrap();
            let until: [i64; 3] = [
                cap.name("y").unwrap().as_str().parse().unwrap_or(0),
                cap.name("m").unwrap().as_str().parse().unwrap_or(0),
                cap.name("d").unwrap().as_str().parse().unwrap_or(0),
            ];
            let Some(p) = prom else {
                skipped.push(ExpirySkipped { why: "noDate", prom, quote: take_chars(sent.trim(), 240), tgt: None });
                continue;
            };
            if until[0] < 1 || !(1..=days_in(until[0], until[1])).contains(&until[2]) {
                skipped.push(ExpirySkipped { why: "noDate", prom, quote: take_chars(sent.trim(), 240), tgt: None });
                continue;
            }
            if let Some(rw) = rewritten {
                if p < rw {
                    skipped.push(ExpirySkipped { why: "rewritten", prom, quote: take_chars(sent.trim(), 240), tgt: None });
                    continue;
                }
            }
            let p8 = format!("{:04}{:02}{:02}", p[0], p[1], p[2]);
            for (lo, hi) in refs {
                let tgts = exp_expand(&lo, hi.as_ref(), &arts);
                if tgts.is_empty() {
                    skipped.push(ExpirySkipped {
                        why: "noTarget",
                        prom,
                        quote: take_chars(sent.trim(), 240),
                        tgt: Some(lo.clone()),
                    });
                }
                for t in tgts {
                    let (mark, mv) = exp_last_mark(&t, &arts, &notes);
                    if mv > p8 || mark > p8 {
                        skipped.push(ExpirySkipped {
                            why: if mv > p8 { "moved" } else { "reamended" },
                            prom,
                            quote: take_chars(sent.trim(), 240),
                            tgt: Some(t),
                        });
                        continue;
                    }
                    let row = ExpiryTarget {
                        art: t.0.clone(),
                        para: t.1.clone(),
                        item: t.2.clone(),
                        expires: until,
                        prom: p,
                        mark: if mark.is_empty() { None } else { d8(&mark) },
                        quote: take_chars(tail.trim(), 240),
                    };
                    let replace = match best.get(&t) {
                        None => true,
                        // 같은 조항을 가리키는 기한이 여럿이면 나중에 공포된 개정이 이긴다.
                        // 기한이 긴 쪽을 남기면 기한을 앞당기는 개정(단축)이 사라진다 (#843).
                        // 같은 부칙 안에서 겹치면 짧은 기한을 택한다.
                        Some(cur) => row.prom > cur.prom || (row.prom == cur.prom && row.expires < cur.expires),
                    };
                    if replace {
                        best.insert(t, row);
                    }
                }
            }
        }
    }
    Expiry { targets: best.into_values().collect(), skipped }
}

#[cfg(test)]
mod tests {
    use crate::parse_law_bytes;

    #[test]
    fn expiry_extracts_multi_para_and_filters_reamended_other_law_proviso() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<법령>
  <기본정보>
    <법령ID>999214</법령ID>
    <법령명_한글>효력기한시험법</법령명_한글>
    <법종구분>법률</법종구분>
    <시행일자>20260101</시행일자>
  </기본정보>
  <조문>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>53</조문번호>
      <조문내용>제53조(연장 근로의 제한)</조문내용>
      <항>
        <항번호>③</항번호>
        <항내용>③ 상시 30명 미만 근로자를 사용하는 사용자는 1주간에 8시간을 초과하지 아니하는 범위에서 근로시간을 추가로 연장할 수 있다. &lt;개정 2018. 3. 20.&gt;</항내용>
      </항>
      <항>
        <항번호>⑥</항번호>
        <항내용>⑥ 제3항에 따른 합의는 서면으로 하여야 한다. &lt;개정 2018. 3. 20.&gt;</항내용>
      </항>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>54</조문번호>
      <조문내용>제54조(재개정 조항) 사용자는 휴게시간을 주어야 한다. &lt;개정 2023. 5. 1.&gt;</조문내용>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>55</조문번호>
      <조문내용>제55조(단서 부칙 조항) 사용자는 유급휴일을 보장하여야 한다. &lt;개정 2018. 3. 20.&gt;</조문내용>
    </조문단위>
  </조문>
  <부칙>
    <부칙단위>
      <부칙공포일자>20180320</부칙공포일자>
      <부칙내용>부칙 &lt;제15513호, 2018. 3. 20.&gt;
제2조(유효기간) 제53조제3항 및 제6항의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제3조(재개정 대상) 제54조의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제4조(다른 법률) 「다른시험법」 제53조제3항의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제5조(단서) 제55조의 개정규정은 2022년 12월 31일까지 효력을 가진다. 다만, 예외를 둔다.</부칙내용>
    </부칙단위>
  </부칙>
</법령>"#;
        let law = parse_law_bytes("test_214.xml", xml.as_bytes(), false, None, false).expect("law parsed");
        assert_eq!(law.expiry.targets.len(), 2);
        let paras: Vec<(crate::py::Int, [i64; 3])> = law
            .expiry
            .targets
            .iter()
            .map(|t| (t.para.clone(), t.expires))
            .collect();
        assert_eq!(paras, vec![(crate::py::Int::Small(3), [2022, 12, 31]), (crate::py::Int::Small(6), [2022, 12, 31])]);
        assert!(law.expiry.targets.iter().all(|t| t.mark == Some([2018, 3, 20])));

        let reasons: Vec<&str> = law.expiry.skipped.iter().map(|s| s.why).collect();
        assert!(reasons.contains(&"reamended"), "expected reamended in {reasons:?}");
        assert!(reasons.contains(&"otherLaw"), "expected otherLaw in {reasons:?}");
        assert!(reasons.contains(&"proviso"), "expected proviso in {reasons:?}");
    }

    #[test]
    fn expiry_rejects_year_zero_date_as_no_date_771() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<법령>
  <기본정보>
    <법령ID>999771</법령ID>
    <법령명_한글>연도영기한시험법</법령명_한글>
    <법종구분>법률</법종구분>
    <시행일자>20260101</시행일자>
  </기본정보>
  <조문>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>10</조문번호>
      <조문내용>제10조(시험) 사용자는 기준을 지켜야 한다. &lt;개정 2018. 3. 20.&gt;</조문내용>
    </조문단위>
  </조문>
  <부칙>
    <부칙단위>
      <부칙공포일자>20180320</부칙공포일자>
      <부칙내용>부칙 &lt;제1호, 2018. 3. 20.&gt; 제2조(유효기간) 제10조의 개정규정은 0000년 2월 29일까지 효력을 가진다.</부칙내용>
    </부칙단위>
  </부칙>
</법령>"#;
        let law = parse_law_bytes("test_771.xml", xml.as_bytes(), false, None, false).expect("law parsed");
        assert!(law.expiry.targets.is_empty());
        assert!(law.expiry.skipped.iter().any(|s| s.why == "noDate"));
    }

    #[test]
    fn expiry_keeps_shortening_amendment_from_latest_promulgation_843() {
        let xml = |first: &str, second: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<법령>
  <기본정보>
    <법령ID>999843</법령ID>
    <법령명_한글>단축기한시험법</법령명_한글>
    <법종구분>법률</법종구분>
    <시행일자>20260101</시행일자>
  </기본정보>
  <조문>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>10</조문번호>
      <조문내용>제10조(시험) 사용자는 기준을 지켜야 한다. &lt;개정 2018. 3. 20.&gt;</조문내용>
    </조문단위>
  </조문>
  <부칙>
    <부칙단위>
      <부칙공포일자>20200101</부칙공포일자>
      <부칙내용>부칙 &lt;제1호, 2020. 1. 1.&gt; 제2조(유효기간) 제10조의 개정규정은 {first}까지 효력을 가진다.</부칙내용>
    </부칙단위>
    <부칙단위>
      <부칙공포일자>20240101</부칙공포일자>
      <부칙내용>부칙 &lt;제2호, 2024. 1. 1.&gt; 제2조(유효기간) 제10조의 개정규정은 {second}까지 효력을 가진다.</부칙내용>
    </부칙단위>
  </부칙>
</법령>"#
            )
        };
        // 뒤에 공포된 개정이 기한을 앞당긴 경우(단축)는 단축된 기한을 남긴다.
        let shortened = xml("2030년 12월 31일", "2025년 6월 30일");
        let law = parse_law_bytes("test_843.xml", shortened.as_bytes(), false, None, false).expect("law parsed");
        assert_eq!(law.expiry.targets.len(), 1);
        let t = &law.expiry.targets[0];
        assert_eq!(t.expires, [2025, 6, 30], "늦게 공포된 단축 개정이 이겨야 한다");
        assert_eq!(t.prom, [2024, 1, 1]);

        // 반대 방향(뒤의 개정이 기한을 늘림)도 최신 공포일을 따른다.
        let lengthened = xml("2025년 6월 30일", "2030년 12월 31일");
        let law2 = parse_law_bytes("test_843b.xml", lengthened.as_bytes(), false, None, false).expect("law parsed");
        assert_eq!(law2.expiry.targets.len(), 1);
        assert_eq!(law2.expiry.targets[0].expires, [2030, 12, 31]);
        assert_eq!(law2.expiry.targets[0].prom, [2024, 1, 1]);
    }

    #[test]
    fn expiry_quote_in_own_title_is_not_other_law_15() {
        // ingest#15: 자기 법 조 제목·괄호 안의 「」 인용만으로 타법(otherLaw)으로
        // 분류해 만료 대상이 소실되면 안 된다. 괄호 밖에서 참조를 지배하는
        // 「다른시험법」 인용은 그대로 otherLaw로 남아야 한다 (INV-05·INV-10).
        let art = |n: u32| {
            format!(
                "<조문단위><조문여부>조문</조문여부><조문번호>{n}</조문번호><조문내용>제{n}조(시험) 사용자는 기준을 지켜야 한다.</조문내용></조문단위>"
            )
        };
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<법령>
  <기본정보>
    <법령ID>999015</법령ID>
    <법령명_한글>인용제목시험법</법령명_한글>
    <법종구분>법률</법종구분>
    <시행일자>20260101</시행일자>
  </기본정보>
  <조문>{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}{}</조문>
  <부칙>
    <부칙단위>
      <부칙공포일자>20180320</부칙공포일자>
      <부칙내용>부칙 &lt;제1호, 2018. 3. 20.&gt;
제2조(「특례」의 유효기간) 제53조의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제3조(유효기간) 제54조(「특례」)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제4조(다른 법률) 「다른시험법」 제55조의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제5조(혼합) 제56조 및 「다른시험법」 제55조의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제6조（「특례」의 유효기간） 제57조의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제7조(유효기간) 제58조(「특례」의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제8조(유효기간) 제59조제1항(제3호는 제외한다)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제9조(유효기간) 제60조(「다른시험법」 제55조)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제10조(유효기간) 제61조제1항제4호("「법인세법」 제24조제2항제4호마목"의 개정부분은 제외한다)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제11조(유효기간) 제62조제1항제1호(제37조의2에 관한 부분으로 한정한다)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제12조(유효기간) 제63조(별표에 따른다)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제13조(유효기간) 제64조(「다른시험법」에 국한한다)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제14조(유효기간) 제65조(「다른시험법」은 적용하지 아니한다)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제15조(유효기간) 제66조(「다른시험법」은 제외한다)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제16조(유효기간) 제67조(「다른시험법」에 따른 신고)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제17조(유효기간) 제68조(「특례특례특례특례특례특례특례특례특례특례특례특례특례특례특례특례특례특례특례특례특례특례특례」)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제18조(유효기간) 제69조(「특례」의 유효기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제19조(유효기간) 제70조(유효기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제20조(유효기간) 제71조(「다른시험법」의 시행 기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제21조(유효기간) 제72조(「다른시험법」 특례)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제22조(유효기간) 제74조의 개정규정(「특례」의 시행 기간)은 2022년 12월 31일까지 효력을 가진다.
제24조(유효기간) 제75조(「다른시험법 제55조」)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제25조(유효기간) 제76조(「다른시험법 제55조의2」의 유효기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제26조(유효기간) 제77조(「Foreign Act § fifty」의 유효기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제27조(유효기간) 제78조(「다른시험법 제오십오조」의 유효기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제28조(유효기간) 제79조(「다른시험 ５５」의 유효기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제29조(「다른시험법」의 유효기간) 제55조의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제30조(「다른시험법」 개정에 따른 유효기간) ① 제55조의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제31조(「Foreign Act § fifty」의 유효기간) 제55조의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제32조(유효기간) 제80조(「몬트리올 의정서」의 시행 기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제33조(유효기간) 제81조(「국제연합헌장 제오십오조」의 유효기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제34조(유효기간) 제82조(「기업회계기준」 특례)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제35조(유효기간) 제83조(「통합공고」의 유효기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제36조(유효기간) 제61조제1항제4호(「가목」 및 「나목」 등)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제37조(유효기간) 제59조제1항(「단서」의 유효기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제38조(유효기간) 제84조(「특례」)(「다른시험법」의 유효기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제39조(유효기간) 제59조제1항(「특례」의 유효기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제40조(유효기간) 제85조(「특례 제오십오조」의 유효기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제41조(유효기간) 제86조(「특례」)(「특례」의 유효기간)의 개정규정은 2022년 12월 31일까지 효력을 가진다.
제23조(유효기간) 제73조의 개정규정은 2022년 12월 31일까지 효력을 가진다(「특례」의 유효기간).</부칙내용>
    </부칙단위>
  </부칙>
</법령>"#,
            art(53),
            art(54),
            art(55),
            art(56),
            art(57),
            art(58),
            art(59),
            art(60),
            art(61),
            art(62),
            art(63),
            art(64),
            art(65),
            art(66),
            art(67),
            art(68),
            art(69),
            art(70),
            art(71),
            art(72),
            art(73),
            art(74),
            art(75),
            art(76),
            art(77),
            art(78),
            art(79),
            art(80),
            art(81),
            art(82),
            art(83),
            art(84),
            art(85),
            art(86)
        );
        let law = parse_law_bytes("test_15_quote.xml", xml.as_bytes(), false, None, false)
            .expect("law parsed");
        let arts: Vec<crate::py::Int> =
            law.expiry.targets.iter().map(|t| t.art.clone()).collect();
        assert_eq!(
            arts,
            vec![
                crate::py::Int::Small(53000),
                crate::py::Int::Small(54000),
                crate::py::Int::Small(57000),
                crate::py::Int::Small(69000)
            ],
            "제목·괄호 안 인용은 자기 법 만료 대상을 막으면 안 된다: skipped={:?}",
            law.expiry.skipped.iter().map(|s| s.why).collect::<Vec<_>>()
        );
        assert!(law.expiry.targets.iter().all(|t| t.expires == [2022, 12, 31]));
        let other_law = law.expiry.skipped.iter().filter(|s| s.why == "otherLaw").count();
        assert_eq!(
            other_law, 32,
            "괄호 밖 타법 인용·닫히지 않은 괄호·자격 괄호 안 타법 인용은 otherLaw로 남아야 한다"
        );
        // 제외·한정 자격 괄호는 제목이 아니므로 지우지 않고 unread로 보류한다
        // (ingest#58 적대 리뷰 BLK-1: 자격 괄호 제거 시 과잉·확대 추출).
        let unread = law.expiry.skipped.iter().filter(|s| s.why == "unread").count();
        assert_eq!(unread, 4, "제외·한정 괄호 문장은 target 없이 unread로 남아야 한다");
    }

    #[test]
    fn expiry_move_and_amend_marks_are_scoped_to_target_15() {
        // ingest#15: 만료 대상이 항·호일 때 이동·개정 표지를 그 대상(과 조 제목 행)에만
        // 한정해 모은다. 같은 조 다른 항의 이동/전문개정이나 조문참고자료의 개정 표지로
        // 대상이 moved/reamended로 소실되면 안 되고, 날짜 없는 이동 표시를 99999999로
        // 접어 항상 공포일보다 미래로 만들면 안 된다. 대상 자신의 늦은 이동·개정은 그대로 막는다.
        let art = |n: u32, inner: &str, note: &str| {
            format!(
                "<조문단위><조문여부>조문</조문여부><조문번호>{n}</조문번호><조문제목>시험</조문제목><조문내용>제{n}조(시험) 사용자는 기준을 지켜야 한다.</조문내용>{inner}{note}</조문단위>"
            )
        };
        let para = |no: &str, body: &str| {
            format!("<항><항번호>{no}</항번호><항내용>{no} {body}</항내용></항>")
        };
        let para_items = |no: &str, body: &str, items: &str| {
            format!("<항><항번호>{no}</항번호><항내용>{no} {body}</항내용>{items}</항>")
        };
        let item = |no: &str, body: &str| {
            format!("<호><호번호>{no}.</호번호><호내용>{no}. {body}</호내용></호>")
        };
        let old = "&lt;개정 2018. 3. 20.&gt;";
        let late = "&lt;개정 2020. 1. 1.&gt;";
        let late_whole = "&lt;전문개정 2020. 1. 1.&gt;";
        // 53: 다른 항(⑥)에 공포일 뒤의 이동 표시
        let a53 = art(53, &format!("{}{}", para("③", &format!("연장 근로 제한 {old}")), para("⑥", &format!("서면 합의 {old} [2020. 1. 1.에서 이동]"))), "");
        // 54: 다른 항(②)에 날짜 없는 이동 표시
        let a54 = art(54, &format!("{}{}", para("①", &format!("휴게시간 {old}")), para("②", "기준 [제6항에서 이동]")), "");
        // 55: 다른 항(②)에 전문개정 표지
        let a55 = art(55, &format!("{}{}", para("①", &format!("유급휴일 {old}")), para("②", &format!("기준 {late_whole}"))), "");
        // 56: 조문참고자료에 공포일 뒤의 개정 표지
        let a56 = art(56, &para("①", &format!("기준 {old}")), "<조문참고자료>&lt;개정 2020. 1. 1.&gt;</조문참고자료>");
        // 57: 다른 항(②)에 보통 개정 표지 (양성 대조)
        let a57 = art(57, &format!("{}{}", para("①", &format!("기준 {old}")), para("②", &format!("기준 {late}"))), "");
        // 58: 대상 항 자신의 늦은 이동 표시 (음성 대조 — moved)
        let a58 = art(58, &para("①", &format!("기준 {old} [2021. 1. 1.에서 이동]")), "");
        // 59: 대상 항 자신의 늦은 개정 표지 (음성 대조 — reamended)
        let a59 = art(59, &para("①", &format!("기준 {late}")), "");
        // 60: 대상 항 자신의 늦은 전문개정 표지 (음성 대조 — reamended)
        let a60 = art(60, &para("①", &format!("기준 {late_whole}")), "");
        // 61: 호 대상 — 같은 항 다른 호(2)에 전문개정 표지
        let a61 = art(61, &para_items("①", "다음 각 호와 같다.", &format!("{}{}", item("1", &format!("기준 {old}")), item("2", &format!("기준 {late_whole}")))), "");
        // 62: 호 대상 — 같은 항 다른 호(2)에 날짜 없는 이동 표시
        let a62 = art(62, &para_items("①", "다음 각 호와 같다.", &format!("{}{}", item("1", &format!("기준 {old}")), item("2", "기준 [제3호에서 이동]"))), "");
        // 63: 호 대상 자신의 늦은 개정 표지 (음성 대조 — reamended)
        let a63 = art(63, &para_items("①", "다음 각 호와 같다.", &item("1", &format!("기준 {late}"))), "");
        // 64: 호 대상 자신의 늦은 이동 표시 (음성 대조 — moved)
        let a64 = art(64, &para_items("①", "다음 각 호와 같다.", &item("1", &format!("기준 {old} [2021. 1. 1.에서 이동]"))), "");
        // 65: 대상 항 자신의 날짜 없는 이동 표시 (99999999로 접지 않는다)
        let a65 = art(65, &para("①", &format!("기준 {old} [제6항에서 이동]")), "");
        // 66: 조 전체 대상 — 같은 조 다른 항(②)의 늦은 이동 표시는 그대로 moved (음성 대조)
        let a66 = art(66, &format!("{}{}", para("①", "기준"), para("②", "기준 [2021. 1. 5.에서 이동]")), "");
        // 67: 조 전체 대상 — 다른 항(②)의 늦은 전문개정 표지는 그대로 reamended (음성 대조)
        let a67 = art(67, &format!("{}{}", para("①", "기준"), para("②", &format!("기준 {late_whole}"))), "");
        // 68: 조 전체 대상 — 조문참고자료의 늦은 개정 표지는 그대로 reamended (음성 대조)
        let a68 = art(68, &para("①", "기준"), "<조문참고자료>&lt;개정 2020. 1. 1.&gt;</조문참고자료>");
        // 69: 항 대상이어도 조 제목 행(조문내용)의 늦은 이동 표시는 그 조 전체의 이동이므로 moved
        let a69 = "<조문단위><조문여부>조문</조문여부><조문번호>69</조문번호><조문제목>시험</조문제목><조문내용>제69조(시험) 사용자는 기준을 지켜야 한다. [2021. 2. 1.에서 이동]</조문내용><항><항번호>①</항번호><항내용>① 기준 &lt;개정 2018. 3. 20.&gt;</항내용></항></조문단위>";
        // 70: 조 전체 대상 — 날짜 없는 이동 표시는 99999999로 접지 않으므로 moved가 아니다
        let a70 = art(70, &format!("{}{}", para("①", &format!("기준 {old}")), para("②", "기준 [제6항에서 이동]")), "");
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<법령>
  <기본정보>
    <법령ID>999015</법령ID>
    <법령명_한글>범위시험법</법령명_한글>
    <법종구분>법률</법종구분>
    <시행일자>20260101</시행일자>
  </기본정보>
  <조문>{a53}{a54}{a55}{a56}{a57}{a58}{a59}{a60}{a61}{a62}{a63}{a64}{a65}{a66}{a67}{a68}{a69}{a70}</조문>
  <부칙>
    <부칙단위>
      <부칙공포일자>20180320</부칙공포일자>
      <부칙내용>부칙 &lt;제1호, 2018. 3. 20.&gt;
제2조(유효기간) 제53조제3항, 제54조제1항, 제55조제1항, 제56조제1항, 제57조제1항, 제58조제1항, 제59조제1항, 제60조제1항, 제61조제1항제1호, 제62조제1항제1호, 제63조제1항제1호, 제64조제1항제1호, 제65조제1항, 제66조, 제67조, 제68조, 제69조제1항, 제70조의 개정규정은 2022년 12월 31일까지 효력을 가진다.</부칙내용>
    </부칙단위>
  </부칙>
</법령>"#
        );
        let law = parse_law_bytes("test_15_scope.xml", xml.as_bytes(), false, None, false)
            .expect("law parsed");
        let got: Vec<(String, String, String, Option<[i64; 3]>)> = law
            .expiry
            .targets
            .iter()
            .map(|t| (format!("{:?}", t.art), format!("{:?}", t.para), format!("{:?}", t.item), t.mark))
            .collect();
        let skipped: Vec<(&str, String)> = law
            .expiry
            .skipped
            .iter()
            .map(|s| (s.why, s.tgt.as_ref().map(|t| format!("{:?}/{:?}/{:?}", t.0, t.1, t.2)).unwrap_or_default()))
            .collect();
        let arts: Vec<crate::py::Int> = law.expiry.targets.iter().map(|t| t.art.clone()).collect();
        assert_eq!(
            arts,
            vec![
                crate::py::Int::Small(53000),
                crate::py::Int::Small(54000),
                crate::py::Int::Small(55000),
                crate::py::Int::Small(56000),
                crate::py::Int::Small(57000),
                crate::py::Int::Small(61000),
                crate::py::Int::Small(62000),
                crate::py::Int::Small(65000),
                crate::py::Int::Small(70000),
            ],
            "targets={got:?} skipped={skipped:?}"
        );
        assert!(law
            .expiry
            .targets
            .iter()
            .all(|t| t.expires == [2022, 12, 31] && t.mark == Some([2018, 3, 20])));
        let moved: Vec<_> = law.expiry.skipped.iter().filter(|s| s.why == "moved").collect();
        assert_eq!(moved.len(), 4, "제58조·제64조(자신)·제66조(조 대상)·제69조(조 제목 행)의 늦은 이동만 moved여야 한다: skipped={skipped:?}");
        let reamended: Vec<_> = law.expiry.skipped.iter().filter(|s| s.why == "reamended").collect();
        assert_eq!(reamended.len(), 5, "제59조·제60조·제63조(자신)·제67조·제68조(조 대상)만 reamended여야 한다: skipped={skipped:?}");
    }

    #[test]
    fn expiry_title_amend_mark_is_ignored_and_article_segments_do_not_bleed_99() {
        // ingest#99 후속 (INV-05·INV-10):
        // (1) 공포일(2018. 3. 20.) 이후의 `제목개정` 표지(내부 공백·전각 괄호·조/항/호/조문참고자료)는
        //     만료 대상을 `reamended`로 탈락시키지 않되, 같은 단위에 실제 `개정/신설/전문개정/본조신설`이
        //     함께 있거나 하위 항·호·목·조문참고자료에 늦은 개정이 있으면 그대로 `reamended`로 막는다.
        // (2) 조 전체 경로가 각 XML 단위를 중복 없이 한 번씩 개별 스캔해, 앞 단위(`조문내용`)의 미닫힘
        //     `&lt;제목개정 ...` 표지가 뒤 단위(`항내용`·`조문참고자료`)의 실제 `&lt;개정 ...&gt;`을 삼키지 않는다.
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<법령>
  <기본정보>
    <법령ID>999099</법령ID>
    <법령명_한글>제목개정기한시험법</법령명_한글>
    <법종구분>법률</법종구분>
    <시행일자>20260101</시행일자>
  </기본정보>
  <조문>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>10</조문번호>
      <조문내용>제10조(시험) 기준을 지킨다. &lt;개정 2018. 3. 20.&gt; [제목개정 2021. 5. 5.]</조문내용>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>11</조문번호>
      <조문내용>제11조(공백 표지) &lt; 제 목 개 정 2021. 5. 5. &gt;</조문내용>
      <항>
        <항번호>①</항번호>
        <항내용>① 기준을 지킨다. 〔제목개정 2021. 5. 6.〕</항내용>
      </항>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>12</조문번호>
      <조문내용>제12조(참고자료 제목개정) 기준을 지킨다. &lt;개정 2018. 3. 20.&gt;</조문내용>
      <호>
        <호번호>1.</호번호>
        <호내용>1. 세부 기준 〈제목개정 2021. 5. 7.〉</호내용>
      </호>
      <조문참고자료>[제목개정 2021. 5. 8.]</조문참고자료>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>13</조문번호>
      <조문내용>제13조(제목개정과 본문개정 동시) 기준을 지킨다. [제목개정 2021. 5. 5.] &lt;개정 2021. 6. 1.&gt;</조문내용>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>14</조문번호>
      <조문내용>제14조(신설 대조) 기준을 지킨다. &lt;신설 2021. 5. 5.&gt;</조문내용>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>15</조문번호>
      <조문내용>제15조(전문개정 대조) 기준을 지킨다. 〔 전 문 개 정 2021. 5. 5. 〕</조문내용>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>16</조문번호>
      <조문내용>제16조(본조신설 대조) 기준을 지킨다. [본조신설 2021. 5. 5.]</조문내용>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>17</조문번호>
      <조문내용>제17조(항 개정 대조)</조문내용>
      <항>
        <항번호>①</항번호>
        <항내용>① 기준을 지킨다. &lt;개정 2021. 5. 5.&gt;</항내용>
      </항>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>18</조문번호>
      <조문내용>제18조(호 개정 대조)</조문내용>
      <항>
        <항번호>①</항번호>
        <항내용>① 다음 각 호와 같다.</항내용>
        <호>
          <호번호>1.</호번호>
          <호내용>1. 기준 &lt;개정 2021. 5. 5.&gt;</호내용>
        </호>
      </항>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>19</조문번호>
      <조문내용>제19조(목 개정 대조)</조문내용>
      <항>
        <항번호>①</항번호>
        <항내용>① 다음 각 호와 같다.</항내용>
        <호>
          <호번호>1.</호번호>
          <호내용>1. 세부</호내용>
          <목><목번호>가.</목번호><목내용>가. 목 기준 &lt;개정 2021. 5. 5.&gt;</목내용></목>
        </호>
      </항>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>20</조문번호>
      <조문내용>제20조(참고자료 개정 대조) 기준을 지킨다.</조문내용>
      <조문참고자료>&lt;개정 2021. 5. 5.&gt;</조문참고자료>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>21</조문번호>
      <조문내용>제21조(미닫힘 제목개정 뒤 항 개정) &lt;제목개정 2018. 3. 20.</조문내용>
      <항>
        <항번호>①</항번호>
        <항내용>① 기준을 지킨다. &lt;개정 2021. 6. 1.&gt;</항내용>
      </항>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>22</조문번호>
      <조문내용>제22조(미닫힘 제목개정 뒤 참고자료 개정) &lt;제목개정 2018. 3. 20.</조문내용>
      <조문참고자료>&lt;개정 2021. 6. 1.&gt;</조문참고자료>
    </조문단위>
    <조문단위>
      <조문여부>조문</조문여부>
      <조문번호>23</조문번호>
      <조문내용>제23조(참고자료 이동 대조) 기준을 지킨다.</조문내용>
      <조문참고자료>[2021. 2. 1.에서 이동]</조문참고자료>
    </조문단위>
  </조문>
  <부칙>
    <부칙단위>
      <부칙공포일자>20180320</부칙공포일자>
      <부칙내용>부칙 &lt;제1호, 2018. 3. 20.&gt;
제2조(유효기간) 제10조, 제11조제1항, 제12조, 제13조, 제14조, 제15조, 제16조, 제17조, 제18조, 제19조, 제20조, 제21조, 제22조 및 제23조의 개정규정은 2022년 12월 31일까지 효력을 가진다.</부칙내용>
    </부칙단위>
  </부칙>
</법령>"#;
        let law = parse_law_bytes("test_99_title_amend.xml", xml.as_bytes(), false, None, false)
            .expect("law parsed");
        let target_tuples: Vec<(crate::py::Int, crate::py::Int, Option<[i64; 3]>)> = law
            .expiry
            .targets
            .iter()
            .map(|t| (t.art.clone(), t.para.clone(), t.mark))
            .collect();
        assert_eq!(
            target_tuples,
            vec![
                (crate::py::Int::Small(10000), crate::py::Int::Small(0), Some([2018, 3, 20])),
                (crate::py::Int::Small(11000), crate::py::Int::Small(1), None),
                (crate::py::Int::Small(12000), crate::py::Int::Small(0), Some([2018, 3, 20])),
            ],
            "제목개정 표지만 있는 조항(10·11①·12)만 만료 대상으로 보존되어야 한다: targets={target_tuples:?}"
        );
        let reamended_arts: Vec<crate::py::Int> = law
            .expiry
            .skipped
            .iter()
            .filter(|s| s.why == "reamended")
            .filter_map(|s| s.tgt.as_ref().map(|t| t.0.clone()))
            .collect();
        assert_eq!(
            reamended_arts,
            vec![
                crate::py::Int::Small(13000),
                crate::py::Int::Small(14000),
                crate::py::Int::Small(15000),
                crate::py::Int::Small(16000),
                crate::py::Int::Small(17000),
                crate::py::Int::Small(18000),
                crate::py::Int::Small(19000),
                crate::py::Int::Small(20000),
                crate::py::Int::Small(21000),
                crate::py::Int::Small(22000),
            ],
            "실제 개정·신설·전문개정·본조신설 및 단위 격리 대상(13..22)은 모두 reamended여야 한다"
        );
        let moved_arts: Vec<crate::py::Int> = law
            .expiry
            .skipped
            .iter()
            .filter(|s| s.why == "moved")
            .filter_map(|s| s.tgt.as_ref().map(|t| t.0.clone()))
            .collect();
        assert_eq!(
            moved_arts,
            vec![crate::py::Int::Small(23000)],
            "참고자료 이동 표지(23)는 moved여야 한다"
        );
    }
}
