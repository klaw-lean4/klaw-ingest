//! 파이썬 str 의미를 그대로 옮긴 작은 도구들.
//!
//! 파이썬의 `str.strip()`, `str.split()`, 정규식 `\s`, `\d`, `str.isdigit()`, `int()` 는
//! 모두 유니코드 기준이다. Rust 표준의 판정과 몇 글자가 다르므로(예: U+001C~U+001F 는
//! 파이썬에서 공백이다), 파이썬이 만든 표(`pytables.rs`)로 같은 판정을 한다.

use crate::pytables::{DECIMAL, DIGIT, SPACE};

fn in_ranges(c: char, rs: &[(u32, u32)]) -> bool {
    let c = c as u32;
    // 표는 오름차순이다
    match rs.binary_search_by(|&(lo, hi)| {
        if hi < c {
            std::cmp::Ordering::Less
        } else if lo > c {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Equal
        }
    }) {
        Ok(_) => true,
        Err(_) => false,
    }
}

/// `str.isspace()` 의 한 글자 판정 (정규식 `\s` 와 같다).
pub fn is_space(c: char) -> bool {
    if c.is_ascii() {
        return matches!(c, '\t' | '\n' | '\x0b' | '\x0c' | '\r' | '\x1c'..='\x1f' | ' ');
    }
    in_ranges(c, SPACE)
}

/// `str.isdecimal()` 의 한 글자 판정 (정규식 `\d` 와 같다). 값도 돌려준다.
pub fn decimal_value(c: char) -> Option<u32> {
    if c.is_ascii_digit() {
        return Some(c as u32 - '0' as u32);
    }
    let u = c as u32;
    let i = DECIMAL.partition_point(|&(_, hi, _)| hi < u);
    if i < DECIMAL.len() {
        let (lo, _hi, v) = DECIMAL[i];
        if lo <= u {
            return Some(v + (u - lo));
        }
    }
    None
}

pub fn is_decimal(c: char) -> bool {
    decimal_value(c).is_some()
}

/// `str.isdigit()`: 빈 문자열이면 False, 모든 글자가 Numeric_Type=Digit|Decimal 이면 True.
/// '²', '①' 처럼 int() 가 받지 않는 글자도 True 다.
pub fn isdigit(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_digit() || in_ranges(c, DIGIT))
}

/// `str.strip()` (인자 없음).
pub fn strip(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// `"".join(s.split())`: 모든 공백 글자를 지운다.
pub fn norm(s: &str) -> String {
    s.chars().filter(|&c| !is_space(c)).collect()
}

/// `s[:n]` (글자 단위).
pub fn prefix_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// 정규식 문자 클래스 본문. `[...]` 안에 넣는다.
fn class_body(rs: &[(u32, u32)]) -> String {
    let mut out = String::new();
    for &(lo, hi) in rs {
        if lo == hi {
            out.push_str(&format!("\\x{{{:X}}}", lo));
        } else {
            out.push_str(&format!("\\x{{{:X}}}-\\x{{{:X}}}", lo, hi));
        }
    }
    out
}

/// 파이썬 `\s` 에 해당하는 클래스 본문.
pub fn space_class() -> String {
    class_body(SPACE)
}

/// 파이썬 `\d` 에 해당하는 클래스 본문.
pub fn decimal_class() -> String {
    let rs: Vec<(u32, u32)> = DECIMAL.iter().map(|&(lo, hi, _)| (lo, hi)).collect();
    class_body(&rs)
}

/// 정수. 조문 번호는 원문 글자 수만큼 커질 수 있으므로(파이썬 int 는 크기 제한이 없다)
/// i64 를 넘으면 10진 문자열로 들고 있는다. 늘 정규형(앞자리 0 없음, i64 에 들면 Small)이다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Int {
    Small(i64),
    Big(String),
}

impl Ord for Int {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        match (self, other) {
            (Int::Small(a), Int::Small(b)) => a.cmp(b),
            (Int::Small(_), Int::Big(_)) => std::cmp::Ordering::Less,
            (Int::Big(_), Int::Small(_)) => std::cmp::Ordering::Greater,
            (Int::Big(a), Int::Big(b)) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
        }
    }
}

impl PartialOrd for Int {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Int {
    pub fn is_zero(&self) -> bool {
        matches!(self, Int::Small(0))
    }
    pub fn write(&self, out: &mut String) {
        match self {
            Int::Small(v) => out.push_str(&v.to_string()),
            Int::Big(s) => out.push_str(s),
        }
    }
    fn from_dec(s: &str) -> Int {
        let t = s.trim_start_matches('0');
        if t.is_empty() {
            return Int::Small(0);
        }
        if t.len() <= 18 {
            Int::Small(t.parse().unwrap())
        } else {
            Int::Big(t.to_string())
        }
    }
    pub fn to_dec(&self) -> String {
        match self {
            Int::Small(v) => v.to_string(),
            Int::Big(s) => s.clone(),
        }
    }
}

impl serde::Serialize for Int {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Int::Small(v) => serializer.serialize_i64(*v),
            Int::Big(s) => {
                let raw = serde_json::value::RawValue::from_string(s.clone())
                    .map_err(serde::ser::Error::custom)?;
                raw.serialize(serializer)
            }
        }
    }
}

/// 파이썬 int() 의 10진 문자열 변환 한도 (sys.get_int_max_str_digits 기본값).
const INT_MAX_STR_DIGITS: usize = 4300;

/// `int(s)`: s 는 isdigit() 가 True 인 문자열만 들어온다. isdecimal 이 아닌 글자가 있으면
/// 파이썬과 같이 ValueError.
pub fn py_int(s: &str) -> Result<Int, String> {
    let mut digits = String::with_capacity(s.len());
    for c in s.chars() {
        match decimal_value(c) {
            Some(v) => digits.push(char::from_digit(v, 10).unwrap()),
            None => return Err(format!("ValueError: invalid literal for int() with base 10: {}", py_repr(s))),
        }
    }
    if digits.len() > INT_MAX_STR_DIGITS {
        return Err(format!(
            "ValueError: Exceeds the limit ({}) for integer string conversion: value has {} digits",
            INT_MAX_STR_DIGITS,
            digits.len()
        ));
    }
    Ok(Int::from_dec(&digits))
}

fn add_dec(a: &str, b: &str) -> String {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut out = Vec::with_capacity(a.len().max(b.len()) + 1);
    let (mut i, mut j, mut carry) = (a.len(), b.len(), 0u8);
    while i > 0 || j > 0 || carry > 0 {
        let mut s = carry;
        if i > 0 {
            i -= 1;
            s += a[i] - b'0';
        }
        if j > 0 {
            j -= 1;
            s += b[j] - b'0';
        }
        out.push(b'0' + s % 10);
        carry = s / 10;
    }
    out.reverse();
    String::from_utf8(out).unwrap()
}

/// `n * 1000 + b`
pub fn mul1000_add(n: &Int, b: &Int) -> Int {
    if let (Int::Small(x), Int::Small(y)) = (n, b) {
        if let Some(v) = x.checked_mul(1000).and_then(|v| v.checked_add(*y)) {
            return Int::Small(v);
        }
    }
    let nd = n.to_dec();
    let nd = if nd == "0" { "0".to_string() } else { nd + "000" };
    Int::from_dec(&add_dec(&nd, &b.to_dec()))
}

/// 오류 문구용 repr (정확한 파이썬 repr 은 아니다: 비교는 오류 여부만 본다).
pub fn py_repr(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn digits() {
        assert!(isdigit("²"));
        assert!(isdigit("①"));
        assert!(py_int("①").is_err());
        assert_eq!(py_int("٣").unwrap(), Int::Small(3));
        assert_eq!(py_int("007").unwrap(), Int::Small(7));
        assert!(!isdigit(""));
        assert!(is_space('\x1c'));
        assert!(is_space('\u{3000}'));
        assert!(!is_space('\u{200b}'));
        let big = py_int("99999999999999999999").unwrap();
        assert_eq!(mul1000_add(&big, &Int::Small(5)), Int::Big("99999999999999999999005".into()));
    }
}
