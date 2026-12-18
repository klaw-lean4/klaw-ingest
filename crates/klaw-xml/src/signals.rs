//! 문언 신호 (#142): `ksem/klawc.py` 의 `text_signals`, `days_in` 을 옮긴 것.
//!
//! parse_law_xml 은 부칙 본문마다 이것을 불러 `add_signals` 를 만든다.
//! 파이썬 정규식의 뒤보기·앞보기·역참조는 Rust `regex` 에 없으므로 손으로 맞춘다.
//! 슬라이스(`text[a:b]`)는 모두 글자 단위다.

use crate::py::{decimal_class, decimal_value, is_decimal, is_space, space_class};
use regex::Regex;
use std::sync::OnceLock;

/// 신호 하나의 내용(info dict).
pub enum SigInfo {
    /// {"cite": …}
    Cite(String),
    /// {"date": [y, m, d], "text": …}
    Date(i64, i64, i64, String),
    /// {"word": …}
    Word(String),
}

/// `text_signals` 의 (종류, 내용, 원문 조각) 하나.
pub struct Signal {
    pub kind: &'static str,
    pub info: SigInfo,
    pub quote: String,
}

struct SRx {
    seq: Regex,
    unit: Regex,
    skip: Regex,
    date1: Regex,
    date2: Regex,
    quote: Regex,
}

fn srx() -> &'static SRx {
    static R: OnceLock<SRx> = OnceLock::new();
    R.get_or_init(|| {
        let sb = space_class();
        let s = format!("[{sb}]");
        let ns = format!("[^{sb}]");
        let d = format!("[{}]", decimal_class());
        let mk = |p: String| Regex::new(&p).unwrap();
        let u = format!("(?:제{d}+(?:조|항|호)(?:의{d}+)?|[가나다라마바사아자차카타파하거너더러머버서어저처커터퍼허]목)");
        SRx {
            // _SIG_SEQ_RX
            seq: mk(format!("{u}{u}+")),
            // _SIG_UNIT_RX
            unit: mk(format!("제{d}+(조|항|호)(?:의{d}+)?|[가나다라마바사아자차카타파하거너더러머버서어저처커터퍼허](목)")),
            // _SIG_SEQ_SKIP_RX: 별표\s*\S*\s*$|(?:…)\s*$ — search 의 참거짓만 쓰므로 파이썬 $(끝의 줄바꿈 앞)와
            // \z 는 같다(끝의 \s* 가 줄바꿈까지 먹을 수 있다)
            skip: mk(format!(r"별표{s}*{ns}*{s}*\z|(?:법령|법률|령|규칙|고시|훈령|예규|조례|공고){s}*\z")),
            // _SIG_DATE_RXS[0] 에서 (?<!\d) 를 뺀 것
            date1: mk(format!("((?:19|20){d}{{2}})년{s}*({d}{{1,2}})월{s}*({d}{{1,2}})일")),
            // _SIG_DATE_RXS[1] 에서 (?<![\d.]) 와 (?!\d) 를 뺀 것
            date2: mk(format!(r"((?:19|20){d}{{2}})\.{s}*({d}{{1,2}})\.{s}*({d}{{1,2}})\.")),
            // _SIG_QUOTE_RX
            quote: mk(r#""[^"]*"|“[^”]*”|「[^」]*」|‘[^’]*’|'[^']*'"#.to_string()),
        }
    })
}

const DAYS: [i64; 12] = [31, 0, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];

/// lean/KLawC/Core/Calendar.lean 의 daysIn 과 같은 정의.
pub fn days_in(y: i64, m: i64) -> i64 {
    if m == 2 {
        let leap = y.rem_euclid(4) == 0 && (y.rem_euclid(100) != 0 || y.rem_euclid(400) == 0);
        return if leap { 29 } else { 28 };
    }
    if (1..=12).contains(&m) {
        DAYS[(m - 1) as usize]
    } else {
        0
    }
}

/// 바이트 위치 → 글자 위치 표 (길이 = 바이트 수 + 1).
fn char_index(text: &str) -> Vec<u32> {
    let mut v = vec![0u32; text.len() + 1];
    let mut ci = 0u32;
    for (b, c) in text.char_indices() {
        for k in 0..c.len_utf8() {
            v[b + k] = ci;
        }
        ci += 1;
    }
    v[text.len()] = ci;
    v
}

/// `chars[max(0, a - 30):b + 30]`
fn around(chars: &[char], a: usize, b: usize) -> String {
    let lo = a.saturating_sub(30);
    let hi = (b + 30).min(chars.len());
    chars[lo..hi].iter().collect()
}

/// `int()` 한 무리의 10진 숫자 (최대 4글자라 i64 로 넉넉하다).
fn dec(s: &str) -> i64 {
    s.chars().fold(0i64, |a, c| a * 10 + decimal_value(c).unwrap() as i64)
}

const DUP_WORDS: [&str; 11] = ["및", "또는", "그", "이", "의", "을", "를", "에", "는", "은", "등"];

/// `text_signals(text)`: 순서는 파이썬과 같다(인용 순서 → 날짜 두 식 → 같은 어절).
pub fn text_signals(text: &str) -> Vec<Signal> {
    let r = srx();
    let chars: Vec<char> = text.chars().collect();
    let ci = char_index(text);
    let mut out = Vec::new();

    // 인용 계층 순서
    for m in r.seq.find_iter(text) {
        let rk: Vec<u8> = r
            .unit
            .captures_iter(m.as_str())
            .map(|u| match u.get(1).or_else(|| u.get(2)).unwrap().as_str() {
                "조" => 0,
                "항" => 1,
                "호" => 2,
                _ => 3,
            })
            .collect();
        let cs = ci[m.start()] as usize;
        let ce = ci[m.end()] as usize;
        let pre: String = chars[cs.saturating_sub(12)..cs].iter().collect();
        if rk[0] == 3 || r.skip.is_match(&pre) {
            continue;
        }
        if rk.windows(2).any(|w| w[1] <= w[0]) {
            out.push(Signal { kind: "citeOrder", info: SigInfo::Cite(m.as_str().to_string()), quote: around(&chars, cs, ce) });
        }
    }

    // 달력에 없는 날짜: 뒤보기·앞보기는 맞은 자리에서 손으로 본다. 그 자리에서 맞는 길이는 하나뿐이라
    // 실패하면 다음 글자에서 다시 찾는 것이 파이썬 finditer 와 같다.
    for (k, rx) in [&r.date1, &r.date2].into_iter().enumerate() {
        let mut pos = 0usize;
        while pos <= text.len() {
            let Some(m) = rx.captures_at(text, pos) else { break };
            let g = m.get(0).unwrap();
            let prev = text[..g.start()].chars().next_back();
            let mut ok = !prev.map_or(false, |c| is_decimal(c) || (k == 1 && c == '.'));
            if ok && k == 1 {
                ok = !text[g.end()..].chars().next().map_or(false, is_decimal);
            }
            if !ok {
                pos = g.start() + text[g.start()..].chars().next().unwrap().len_utf8();
                continue;
            }
            pos = g.end();
            let (y, mo, d) = (dec(&m[1]), dec(&m[2]), dec(&m[3]));
            if mo == 0 || d == 0 {
                continue; // 자리 표시자
            }
            if d > days_in(y, mo) {
                let (cs, ce) = (ci[g.start()] as usize, ci[g.end()] as usize);
                out.push(Signal {
                    kind: "invalidDate",
                    info: SigInfo::Date(y, mo, d, g.as_str().to_string()),
                    quote: around(&chars, cs, ce),
                });
            }
        }
    }

    // 같은 어절 연속: 인용 자리는 같은 길이의 Q 로, 표 줄은 같은 길이의 공백으로
    let tq = r.quote.replace_all(text, |c: &regex::Captures| "Q".repeat(c[0].chars().count()));
    let tq: Vec<char> = tq
        .split('\n')
        .map(|ln| if ln.contains('│') || ln.contains('┃') { " ".repeat(ln.chars().count()) } else { ln.to_string() })
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .collect();
    let words: Vec<Vec<char>> = DUP_WORDS.iter().map(|w| w.chars().collect()).collect();
    let n = tq.len();
    let mut p = 0usize;
    // (?<![^\s(])(및|…|등)\s+\1(?=\s)
    'outer: while p < n {
        if p == 0 || is_space(tq[p - 1]) || tq[p - 1] == '(' {
            for w in &words {
                if !tq[p..].starts_with(w) {
                    continue;
                }
                // 갈래끼리 앞부분이 겹치지 않으므로 이 자리에서 맞을 수 있는 갈래는 이것뿐이다
                let j = p + w.len();
                let mut k = j;
                while k < n && is_space(tq[k]) {
                    k += 1;
                }
                let e = k + w.len();
                if k > j && tq[k..].starts_with(w) && e < n && is_space(tq[e]) {
                    out.push(Signal {
                        kind: "repeatedWord",
                        info: SigInfo::Word(w.iter().collect()),
                        quote: around(&chars, p, e),
                    });
                    p = e;
                    continue 'outer;
                }
                break;
            }
        }
        p += 1;
    }
    out
}
