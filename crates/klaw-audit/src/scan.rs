//! `ksem/source_audit.py` 의 `_scan_xml` 을 옮긴 엄격한 XML 1.0 스캐너.
//!
//! 파이썬은 `xml.etree.ElementTree.iterparse`(expat)로 읽는다. 이 스캐너는 expat 이 받아들이는
//! 문서 가운데 **확실히 판단할 수 있는 부분집합**만 직접 판정하고, 나머지는 모두 `Defer` 로 돌려
//! 파이썬 `_scan_xml` 이 그 파일만 다시 읽게 한다. 그래서 오류 문구(`str(ET.ParseError)`)와
//! 오류 파일의 부분 집계(오류 직전까지 센 요소·글자 수)도 파이썬과 같다.
//!
//! 직접 판정하는 부분집합:
//! - 인코딩: BOM 없음 또는 UTF-8 BOM, XML 선언이 없거나 `version="1.0|1.1"`·
//!   `encoding="UTF-8|utf8"`(대소문자·하이픈 유무 무시)·`standalone="yes|no"` 만 있는 선언.
//!   UTF-16은 BOM이 있어도, 없어도 첫 코드 단위(`<`·공백) 패턴으로 LE/BE를 알아내 직접 디코딩한다.
//!   이때 선언의 인코딩은 실제 바이트 순서와 맞는 `UTF-16`·`UTF-16LE`·`UTF-16BE`만 받는다.
//! - DOCTYPE 없음, 처리 지시(PI) 없음, 이름공간 없음(이름에 `:` 없음, `xmlns` 속성 없음).
//! - 이름 글자: ASCII `[A-Za-z_][A-Za-z0-9._-]*`, 한글 음절(U+AC00–D7A3), 한자(U+4E00–9FA5).
//!   다른 비ASCII 글자가 이름 자리에 오면 미룬다.
//! - 참조: `&lt; &gt; &amp; &apos; &quot;` 와 `&#N;`·`&#xH;`(XML Char 인 것).
//!
//! 이 부분집합 안에서 잘못된 문서(짝 안 맞는 태그, `]]>`, 주석 안의 `--`, 중복 속성,
//! 정의 안 된 엔티티 등)는 `Defer` 로 돌린다. 즉 이 스캐너가 `Valid` 를 내는 것은
//! "expat 도 받아들이고 집계가 같다"고 확신할 때뿐이다.
//!
//! 글자 수 규칙(파이썬과 같음): 뿌리 요소 안에서 태그(여는·닫는) 사이의 글자 조각마다,
//! 조각이 파이썬 `str.strip()` 기준 공백만이 아니면 `len()`(코드 포인트 수)을 더한다.
//! 주석은 조각을 끊지 않는다(TreeBuilder 가 주석을 버리고 글자를 이어 붙임).
//! expat 의 줄 끝 정규화(`\r\n`→`\n`, 홀로 선 `\r`→`\n`)를 따른다. `&#13;` 은 정규화하지 않는다.

use memchr::memmem;
use std::collections::HashSet;

/// 태그당 속성 이름 중복 검사용 집합.
/// 속성 8개 이하는 인라인 `Vec`만 써 해시 할당을 피하고, 9개 이상이면 `HashSet`으로 승격해
/// 대량 속성 태그에서도 `O(k)` 선형 시간으로 검사한다 (#13).
pub(crate) struct AttrSet<'a> {
    small: Vec<&'a str>,
    large: Option<HashSet<&'a str>>,
}

impl<'a> AttrSet<'a> {
    pub(crate) fn new() -> Self {
        Self {
            small: Vec::with_capacity(8),
            large: None,
        }
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        self.small.clear();
        if let Some(set) = &mut self.large {
            set.clear();
        }
    }

    /// 처음 보는 이름이면 넣고 `true`, 이미 있으면 `false`를 돌려준다.
    #[inline]
    pub(crate) fn insert(&mut self, name: &'a str) -> bool {
        if let Some(set) = &mut self.large {
            if !set.is_empty() {
                return set.insert(name);
            }
        }
        if self.small.contains(&name) {
            return false;
        }
        if self.small.len() < 8 {
            self.small.push(name);
            true
        } else {
            let set = self.large.get_or_insert_with(|| HashSet::with_capacity(32));
            for &prev in &self.small {
                set.insert(prev);
            }
            self.small.clear();
            set.insert(name)
        }
    }
}

pub enum Verdict {
    Valid {
        root: String,
        elements: u64,
        chars: u64,
    },
    Defer(&'static str),
}

/// 오류(또는 `Defer`) 지점까지 센 부분 집계.
///
/// `Valid`이면 전체 집계와 같다. `Defer`인 문서는 부분집합 밖의 적법한 문서일 수도 있으므로,
/// 호출자는 폴백 파서까지 실패로 확정했을 때만 이 값을 오류 파일의 부분 집계로 써야 한다.
/// 뿌리 요소의 여는 태그를 다 읽기 전에 멈추면 `root`는 `None`이고 집계는 0이다.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PartialCounts {
    pub root: Option<String>,
    pub elements: u64,
    pub chars: u64,
}

type R<T> = Result<T, &'static str>;

/// 바이트를 읽은 실제 인코딩. 선언의 `encoding` 값이 이와 맞는지 검사한다.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Enc {
    Utf8,
    Utf16Le,
    Utf16Be,
}

/// `UTF-8`의 대소문자·하이픈 유무 변형(`utf8`, `Utf-8` 등)을 받는다.
fn is_utf8_alias(v: &str) -> bool {
    v.eq_ignore_ascii_case("utf-8") || v.eq_ignore_ascii_case("utf8")
}

/// 파이썬 `str.isspace()` 와 같은 공백 집합(XML Char 로 나올 수 있는 것과 아닌 것 모두).
#[inline]
pub fn py_isspace(c: char) -> bool {
    matches!(
        c as u32,
        0x09..=0x0D
            | 0x1C..=0x20
            | 0x85
            | 0xA0
            | 0x1680
            | 0x2000..=0x200A
            | 0x2028
            | 0x2029
            | 0x202F
            | 0x205F
            | 0x3000
    )
}

/// roxmltree DOM의 요소 수와 글자 수를 센다. 글자 수 규칙은 이 스캐너와 같다:
/// 요소 안에서 자식 요소로 끊긴 글자 조각마다, 공백만으로 된 조각이 아니면 길이를 더한다.
/// 주석·처리 지시는 조각을 끊지 않는다.
///
/// 깊게 중첩된 문서에서 호출 스택이 넘치지 않도록 명시적 스택으로 돈다.
/// 집계는 합산이라 자식을 방문하는 순서는 결과에 영향을 주지 않는다.
pub fn count_roxml_dom(node: roxmltree::Node<'_, '_>, elements: &mut u64, chars: &mut u64) {
    let mut stack = vec![node];
    while let Some(node) = stack.pop() {
        *elements += 1;
        let mut seg_len = 0u64;
        let mut nonspace = false;
        for ch in node.children() {
            if ch.is_text() {
                if let Some(t) = ch.text() {
                    for c in t.chars() {
                        seg_len += 1;
                        if !py_isspace(c) {
                            nonspace = true;
                        }
                    }
                }
            } else if ch.is_element() {
                if nonspace {
                    *chars += seg_len;
                }
                seg_len = 0;
                nonspace = false;
                stack.push(ch);
            }
        }
        if nonspace {
            *chars += seg_len;
        }
    }
}

#[inline]
fn is_xml_char(c: u32) -> bool {
    matches!(c, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
}

#[inline]
fn is_s(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

struct Seg {
    len: u64,
    nonspace: bool,
}

struct P<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
}

impl<'a> P<'a> {
    #[inline]
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }
    #[inline]
    fn starts(&self, pat: &[u8]) -> bool {
        self.b[self.i..].starts_with(pat)
    }
    fn skip_s(&mut self) -> usize {
        let st = self.i;
        while self.i < self.b.len() && is_s(self.b[self.i]) {
            self.i += 1;
        }
        self.i - st
    }
    #[inline]
    fn char_at(&self) -> Option<char> {
        self.s[self.i..].chars().next()
    }

    /// 이름을 읽는다. 부분집합 밖의 글자가 이름 자리에 있으면 미룬다.
    fn name(&mut self) -> R<&'a str> {
        let st = self.i;
        let mut first = true;
        loop {
            let Some(b) = self.peek() else { break };
            if b < 0x80 {
                let ok = b.is_ascii_alphabetic()
                    || b == b'_'
                    || (!first && (b.is_ascii_digit() || b == b'.' || b == b'-'));
                if b == b':' {
                    return Err("namespace");
                }
                if !ok {
                    break;
                }
                self.i += 1;
            } else {
                let c = self.char_at().unwrap();
                let u = c as u32;
                if (0xAC00..=0xD7A3).contains(&u) || (0x4E00..=0x9FA5).contains(&u) {
                    self.i += c.len_utf8();
                } else {
                    return Err("name-char");
                }
            }
            first = false;
        }
        if self.i == st {
            return Err("name-expected");
        }
        Ok(&self.s[st..self.i])
    }

    /// `&` 뒤의 참조를 읽어 글자 하나를 돌려준다.
    fn reference(&mut self) -> R<char> {
        debug_assert_eq!(self.peek(), Some(b'&'));
        self.i += 1;
        if self.peek() == Some(b'#') {
            self.i += 1;
            let hex = self.peek() == Some(b'x');
            if hex {
                self.i += 1;
            }
            let st = self.i;
            let mut v: u32 = 0;
            while let Some(b) = self.peek() {
                let d = if hex {
                    (b as char).to_digit(16)
                } else {
                    (b as char).to_digit(10)
                };
                let Some(d) = d else { break };
                v = v
                    .saturating_mul(if hex { 16 } else { 10 })
                    .saturating_add(d);
                self.i += 1;
            }
            if self.i == st || self.peek() != Some(b';') {
                return Err("bad-charref");
            }
            self.i += 1;
            if !is_xml_char(v) {
                return Err("bad-charref");
            }
            return char::from_u32(v).ok_or("bad-charref");
        }
        let n = self.name()?;
        if self.peek() != Some(b';') {
            return Err("bad-entityref");
        }
        self.i += 1;
        match n {
            "lt" => Ok('<'),
            "gt" => Ok('>'),
            "amp" => Ok('&'),
            "apos" => Ok('\''),
            "quot" => Ok('"'),
            _ => Err("undefined-entity"),
        }
    }

    /// `<!--` 뒤부터 주석 끝까지.
    fn comment(&mut self) -> R<()> {
        self.i += 4;
        match memmem::find(&self.b[self.i..], b"--") {
            Some(k) => {
                self.i += k + 2;
                if self.peek() != Some(b'>') {
                    return Err("comment-dashdash");
                }
                self.i += 1;
                Ok(())
            }
            None => Err("comment-eof"),
        }
    }

    fn eq(&mut self) -> R<()> {
        self.skip_s();
        if self.peek() != Some(b'=') {
            return Err("eq");
        }
        self.i += 1;
        self.skip_s();
        Ok(())
    }

    fn quoted_simple(&mut self) -> R<&'a str> {
        let q = self.peek().ok_or("eof")?;
        if q != b'"' && q != b'\'' {
            return Err("quote");
        }
        self.i += 1;
        let st = self.i;
        let k = memchr::memchr(q, &self.b[self.i..]).ok_or("eof")?;
        self.i += k + 1;
        Ok(&self.s[st..st + k])
    }

    /// 문서 맨 앞의 XML 선언(있으면). 부분집합 밖이면 미룬다.
    fn xml_decl(&mut self, enc: Enc) -> R<()> {
        if !(self.starts(b"<?xml") && self.b.get(self.i + 5).map_or(false, |&b| is_s(b))) {
            return Ok(());
        }
        self.i += 5;
        self.skip_s();
        if !self.starts(b"version") {
            return Err("decl");
        }
        self.i += 7;
        self.eq()?;
        // 1.1 문서도 이 부분집합(1.0 기준으로도 적법한 이름·글자만) 안에서는 집계가 같다.
        // 1.1에서만 허용되는 글자·이름은 아래 검사에서 걸려 `Defer`로 돌아간다.
        if !matches!(self.quoted_simple()?, "1.0" | "1.1") {
            return Err("decl-version");
        }
        let mut seen_enc = false;
        let mut seen_sa = false;
        loop {
            let had_s = self.skip_s() > 0;
            if self.starts(b"?>") {
                self.i += 2;
                return Ok(());
            }
            if !had_s {
                return Err("decl");
            }
            if !seen_enc && !seen_sa && self.starts(b"encoding") {
                self.i += 8;
                self.eq()?;
                let v = self.quoted_simple()?;
                let ok = match enc {
                    Enc::Utf8 => is_utf8_alias(v),
                    Enc::Utf16Le => {
                        v.eq_ignore_ascii_case("utf-16") || v.eq_ignore_ascii_case("utf-16le")
                    }
                    Enc::Utf16Be => {
                        v.eq_ignore_ascii_case("utf-16") || v.eq_ignore_ascii_case("utf-16be")
                    }
                };
                if !ok {
                    return Err("decl-encoding");
                }
                seen_enc = true;
            } else if !seen_sa && self.starts(b"standalone") {
                self.i += 10;
                self.eq()?;
                let v = self.quoted_simple()?;
                if v != "yes" && v != "no" {
                    return Err("decl-standalone");
                }
                seen_sa = true;
            } else {
                return Err("decl");
            }
        }
    }

    /// 여는 태그(`<` 다음부터). 빈 요소면 true.
    fn start_tag(&mut self, attrs: &mut AttrSet<'a>) -> R<(&'a str, bool)> {
        let name = self.name()?;
        attrs.clear();
        loop {
            let had_s = self.skip_s() > 0;
            match self.peek() {
                Some(b'>') => {
                    self.i += 1;
                    return Ok((name, false));
                }
                Some(b'/') => {
                    self.i += 1;
                    if self.peek() != Some(b'>') {
                        return Err("empty-tag");
                    }
                    self.i += 1;
                    return Ok((name, true));
                }
                None => return Err("eof"),
                _ => {}
            }
            if !had_s {
                return Err("attr-space");
            }
            let an = self.name()?;
            if an == "xmlns" {
                return Err("namespace");
            }
            if !attrs.insert(an) {
                return Err("dup-attr");
            }
            self.eq()?;
            let q = self.peek().ok_or("eof")?;
            if q != b'"' && q != b'\'' {
                return Err("quote");
            }
            self.i += 1;
            loop {
                match self.peek() {
                    None => return Err("eof"),
                    Some(b) if b == q => {
                        self.i += 1;
                        break;
                    }
                    Some(b'<') => return Err("lt-in-attr"),
                    Some(b'&') => {
                        self.reference()?;
                    }
                    Some(_) => self.i += 1,
                }
            }
        }
    }
}

/// 글자 조각에 날 글(raw) 구간을 더한다. 줄 끝 정규화를 따른다.
#[inline]
fn add_raw(seg: &mut Seg, s: &str) {
    let b = s.as_bytes();
    // 코드 포인트 수 = 연속 바이트가 아닌 바이트 수, `\r\n` 은 한 글자.
    let mut n = 0u64;
    for &x in b {
        n += ((x & 0xC0) != 0x80) as u64;
    }
    let crlf = memmem::find_iter(b, b"\r\n").count() as u64;
    seg.len += n - crlf;
    if !seg.nonspace {
        for c in s.chars() {
            if !py_isspace(c) {
                seg.nonspace = true;
                break;
            }
        }
    }
}

#[inline]
fn flush(seg: &mut Seg, chars: &mut u64) {
    if seg.nonspace {
        *chars += seg.len;
    }
    seg.len = 0;
    seg.nonspace = false;
}

#[cfg(test)]
pub fn scan_bytes(data: &[u8]) -> Verdict {
    scan_bytes_with_partial(data).0
}

/// `scan_bytes`와 같되, 멈춘 지점까지의 부분 집계를 함께 돌려준다.
pub fn scan_bytes_with_partial(data: &[u8]) -> (Verdict, PartialCounts) {
    // UTF-32 BOM·패턴은 UTF-16으로 오인하지 않고 미룬다.
    if data.starts_with(&[0xFF, 0xFE, 0x00, 0x00])
        || data.starts_with(&[0x00, 0x00, 0xFE, 0xFF])
        || data.starts_with(&[0x3C, 0x00, 0x00, 0x00])
        || data.starts_with(&[0x00, 0x00, 0x00, 0x3C])
    {
        return (Verdict::Defer("utf32"), PartialCounts::default());
    }
    match decode_utf16_inner(data) {
        Utf16Decode::Ok { be, text } => scan_text(
            text.as_bytes(),
            if be { Enc::Utf16Be } else { Enc::Utf16Le },
        ),
        Utf16Decode::Bad { be, reason, prefix } => {
            // 디코딩이 끊긴 지점 앞까지만 세어 부분 집계로 남기고, 판정은 미룬다.
            let enc = if be { Enc::Utf16Be } else { Enc::Utf16Le };
            let (_, partial) = scan_text(prefix.as_bytes(), enc);
            (Verdict::Defer(reason), partial)
        }
        Utf16Decode::Not => {
            let data = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data);
            scan_text(data, Enc::Utf8)
        }
    }
}

enum Utf16Decode {
    Not,
    Ok {
        be: bool,
        text: String,
    },
    /// UTF-16으로 보이지만 디코딩이 끊겼다. `prefix`는 끊기기 앞까지 디코딩된 글자다.
    Bad {
        be: bool,
        reason: &'static str,
        prefix: String,
    },
}

/// UTF-16 문서(BOM 유무 모두)를 알아내 디코딩한다. `(빅엔디언 여부, 글자)`를 돌려준다.
///
/// BOM이 없으면 첫 코드 단위가 `<`나 XML 공백인 패턴(`3C 00`·`00 3C` 등)으로 바이트 순서를 정한다.
/// UTF-16이 아니거나, 홀수 바이트·짝 없는 서로게이트·이중 BOM이면 `None`이다.
/// 폴백 파서 경로도 BOM 없는 UTF-16을 받아들이려면 이 함수를 쓰면 된다.
pub fn decode_utf16(data: &[u8]) -> Option<(bool, String)> {
    match decode_utf16_inner(data) {
        Utf16Decode::Ok { be, text } => Some((be, text)),
        _ => None,
    }
}

fn decode_utf16_inner(data: &[u8]) -> Utf16Decode {
    // XML 문서는 `<`나 공백으로 시작하므로, BOM이 없어도 첫 코드 단위 패턴으로 순서를 정할 수 있다.
    // 이런 바이트열은 적법한 UTF-8 XML일 수 없어 오인할 위험이 없다.
    let (be, body) = if let Some(body) = data.strip_prefix(&[0xFF, 0xFE]) {
        (false, body)
    } else if let Some(body) = data.strip_prefix(&[0xFE, 0xFF]) {
        (true, body)
    } else if data.len() >= 2
        && data[1] == 0
        && matches!(data[0], b'<' | b' ' | b'\t' | b'\r' | b'\n')
    {
        (false, data)
    } else if data.len() >= 2
        && data[0] == 0
        && matches!(data[1], b'<' | b' ' | b'\t' | b'\r' | b'\n')
    {
        (true, data)
    } else {
        return Utf16Decode::Not;
    };
    let odd = body.len() % 2 != 0;
    let units = body.chunks_exact(2).map(|c| {
        if be {
            u16::from_be_bytes([c[0], c[1]])
        } else {
            u16::from_le_bytes([c[0], c[1]])
        }
    });
    let mut text = String::with_capacity(body.len());
    for r in char::decode_utf16(units) {
        match r {
            Ok(c) => text.push(c),
            Err(_) => {
                return Utf16Decode::Bad {
                    be,
                    reason: "utf16-surrogate",
                    prefix: text,
                }
            }
        }
    }
    if text.starts_with('\u{FEFF}') {
        return Utf16Decode::Bad {
            be,
            reason: "double-bom",
            prefix: text,
        };
    }
    if odd {
        return Utf16Decode::Bad {
            be,
            reason: "utf16-odd",
            prefix: text,
        };
    }
    Utf16Decode::Ok { be, text }
}

fn scan_text(data: &[u8], enc: Enc) -> (Verdict, PartialCounts) {
    let Ok(s) = std::str::from_utf8(data) else {
        return (Verdict::Defer("utf8"), PartialCounts::default());
    };
    // XML Char 가 아닌 글자: C0 제어 문자(탭·줄바꿈·CR 제외), U+FFFE, U+FFFF. 서로게이트는 UTF-8 검사에서 걸린다.
    // 그 글자 앞까지만 세어 부분 집계를 남기고, 판정은 반드시 `Defer`로 강제한다.
    let bad_at = [
        data.iter()
            .position(|&b| b < 0x20 && b != 0x9 && b != 0xA && b != 0xD),
        memmem::find(data, b"\xEF\xBF\xBE"),
        memmem::find(data, b"\xEF\xBF\xBF"),
    ]
    .into_iter()
    .flatten()
    .min();
    let (s, data) = match bad_at {
        Some(k) => (&s[..k], &data[..k]),
        None => (s, data),
    };
    let mut counts = Counts {
        root: String::new(),
        elements: 0,
        chars: 0,
        seg: Seg {
            len: 0,
            nonspace: false,
        },
    };
    let result = parse_document(s, data, enc, &mut counts);
    // 아직 태그 경계에서 확정되지 않은 글자 조각도 오류 지점 앞까지 센 것으로 본다.
    // `Valid`일 때는 뿌리 닫는 태그에서 이미 확정돼 조각이 비어 있다.
    let partial = PartialCounts {
        root: (!counts.root.is_empty()).then(|| counts.root.clone()),
        elements: counts.elements,
        chars: counts.chars
            + if counts.seg.nonspace {
                counts.seg.len
            } else {
                0
            },
    };
    let verdict = match (result, bad_at) {
        (Ok(()), None) => Verdict::Valid {
            root: counts.root,
            elements: counts.elements,
            chars: counts.chars,
        },
        (_, Some(_)) => Verdict::Defer("bad-char"),
        (Err(e), None) => Verdict::Defer(e),
    };
    (verdict, partial)
}

/// 파싱 도중 누적되는 집계. 오류로 멈춰도 부분 집계를 꺼낼 수 있게 밖에 둔다.
struct Counts {
    root: String,
    elements: u64,
    chars: u64,
    seg: Seg,
}

fn parse_document(s: &str, data: &[u8], enc: Enc, counts: &mut Counts) -> R<()> {
    let Counts {
        root,
        elements,
        chars,
        seg,
    } = counts;
    let mut p = P { s, b: data, i: 0 };
    p.xml_decl(enc)?;
    // 프롤로그: 공백과 주석만.
    loop {
        p.skip_s();
        if p.starts(b"<!--") {
            p.comment()?;
            continue;
        }
        if p.starts(b"<?") {
            return Err("pi");
        }
        if p.starts(b"<!") {
            return Err("doctype");
        }
        if p.peek() == Some(b'<') {
            break;
        }
        return Err("prolog");
    }
    let mut stack: Vec<&str> = Vec::with_capacity(64);
    let mut attrs = AttrSet::new();
    // 뿌리 요소
    p.i += 1;
    let (name, empty) = p.start_tag(&mut attrs)?;
    root.push_str(name);
    if empty {
        *elements += 1;
    } else {
        stack.push(name);
    }
    while !stack.is_empty() {
        let rest = &p.b[p.i..];
        let k = match memchr::memchr2(b'<', b'&', rest) {
            Some(k) => k,
            None => {
                // 닫히지 않은 문서라도 끝까지의 글자는 부분 집계에 남긴다.
                let run = &p.s[p.i..];
                match memmem::find(run.as_bytes(), b"]]>") {
                    Some(j) => add_raw(seg, &run[..j]),
                    None => add_raw(seg, run),
                }
                return Err("eof");
            }
        };
        if k > 0 {
            let run = &p.s[p.i..p.i + k];
            if let Some(j) = memmem::find(run.as_bytes(), b"]]>") {
                add_raw(seg, &run[..j]);
                return Err("cdata-end-in-content");
            }
            add_raw(seg, run);
            p.i += k;
        }
        if p.peek() == Some(b'&') {
            let c = p.reference()?;
            seg.len += 1;
            if !py_isspace(c) {
                seg.nonspace = true;
            }
            continue;
        }
        // '<'
        let nb = p.b.get(p.i + 1).copied();
        match nb {
            Some(b'/') => {
                p.i += 2;
                let n = p.name()?;
                p.skip_s();
                if p.peek() != Some(b'>') {
                    return Err("end-tag");
                }
                p.i += 1;
                if stack.pop() != Some(n) {
                    return Err("mismatch");
                }
                flush(seg, chars);
                *elements += 1;
            }
            Some(b'!') => {
                if p.starts(b"<!--") {
                    p.comment()?;
                } else if p.starts(b"<![CDATA[") {
                    p.i += 9;
                    let Some(k) = memmem::find(&p.b[p.i..], b"]]>") else {
                        add_raw(seg, &p.s[p.i..]);
                        return Err("eof");
                    };
                    let run = &p.s[p.i..p.i + k];
                    add_raw(seg, run);
                    p.i += k + 3;
                } else {
                    return Err("markup-decl");
                }
            }
            Some(b'?') => return Err("pi"),
            _ => {
                p.i += 1;
                let (n, empty) = p.start_tag(&mut attrs)?;
                flush(seg, chars);
                if empty {
                    *elements += 1;
                } else {
                    stack.push(n);
                }
            }
        }
    }
    // 에필로그: 공백과 주석만.
    loop {
        p.skip_s();
        if p.i >= p.b.len() {
            break;
        }
        if p.starts(b"<!--") {
            p.comment()?;
            continue;
        }
        return Err("epilog");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid(data: &[u8]) -> (String, u64, u64) {
        match scan_bytes(data) {
            Verdict::Valid {
                root,
                elements,
                chars,
            } => (root, elements, chars),
            Verdict::Defer(why) => panic!("Valid여야 하는데 Defer({why})"),
        }
    }

    fn utf16(s: &str, be: bool, bom: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if bom {
            out.extend_from_slice(if be { &[0xFE, 0xFF] } else { &[0xFF, 0xFE] });
        }
        for u in s.encode_utf16() {
            out.extend_from_slice(&if be { u.to_be_bytes() } else { u.to_le_bytes() });
        }
        out
    }

    #[test]
    fn decl_version_1_1_and_utf8_aliases() {
        for decl in [
            r#"<?xml version="1.1"?><a>hi</a>"#,
            r#"<?xml version="1.1" encoding="utf8"?><a>hi</a>"#,
            r#"<?xml version='1.0' encoding='UTF8'?><a>hi</a>"#,
            r#"<?xml version="1.0" encoding="Utf-8" standalone="yes"?><a>hi</a>"#,
            r#"<?xml version="1.0" encoding="uTf8"?><a>hi</a>"#,
        ] {
            assert_eq!(valid(decl.as_bytes()), ("a".into(), 1, 2), "{decl}");
        }
        for decl in [
            r#"<?xml version="1.2"?><a/>"#,
            r#"<?xml version="2.0"?><a/>"#,
            r#"<?xml version="1.0" encoding="euc-kr"?><a/>"#,
            r#"<?xml version="1.0" encoding="UTF-16"?><a/>"#,
        ] {
            assert!(
                matches!(scan_bytes(decl.as_bytes()), Verdict::Defer(_)),
                "{decl}"
            );
        }
    }

    #[test]
    fn utf16_without_bom_by_pattern_and_decl() {
        // 선언이 있는 경우: 실제 바이트 순서와 맞는 인코딩 이름만 받는다.
        for be in [false, true] {
            let name = if be { "UTF-16BE" } else { "UTF-16LE" };
            for enc in ["UTF-16", name] {
                let doc = format!(
                    r#"<?xml version="1.0" encoding="{enc}"?><법령><조문>한글</조문></법령>"#
                );
                assert_eq!(valid(&utf16(&doc, be, false)), ("법령".into(), 2, 2));
            }
            // 선언이 없어도 첫 코드 단위 패턴으로 알아낸다(한글 뿌리 이름 포함).
            assert_eq!(
                valid(&utf16("<법령>본문</법령>", be, false)),
                ("법령".into(), 1, 2)
            );
            assert_eq!(valid(&utf16("  <a>hi</a>", be, false)), ("a".into(), 1, 2));
            // BOM이 있는 경우도 같은 집계다.
            assert_eq!(valid(&utf16("<a>hi</a>", be, true)), ("a".into(), 1, 2));
            // 선언과 실제 순서가 어긋나거나 UTF-8이라 적혀 있으면 미룬다.
            let wrong = if be { "UTF-16LE" } else { "UTF-16BE" };
            for enc in [wrong, "UTF-8", "utf8"] {
                let doc = format!(r#"<?xml version="1.0" encoding="{enc}"?><a/>"#);
                assert!(
                    matches!(scan_bytes(&utf16(&doc, be, false)), Verdict::Defer(_)),
                    "{enc}"
                );
            }
        }
        // 홀수 바이트·짝 없는 서로게이트·UTF-32는 Valid로 새지 않는다.
        let mut odd = utf16("<a>hi</a>", false, false);
        odd.push(0);
        assert!(matches!(scan_bytes(&odd), Verdict::Defer("utf16-odd")));
        let mut surrogate = utf16("<a>hi", false, false);
        surrogate.extend_from_slice(&[0x00, 0xD8]); // 홀로 선 높은 서로게이트
        let (v, partial) = scan_bytes_with_partial(&surrogate);
        assert!(matches!(v, Verdict::Defer("utf16-surrogate")));
        assert_eq!(partial.root.as_deref(), Some("a"));
        assert_eq!(partial.chars, 2);
        let mut utf32 = vec![0xFF, 0xFE, 0x00, 0x00];
        utf32.extend_from_slice(&utf16("<a/>", false, false));
        assert!(matches!(scan_bytes(&utf32), Verdict::Defer("utf32")));
        // 폴백 경로용 디코딩 도우미도 같은 판정을 한다.
        assert_eq!(
            decode_utf16(&utf16("<a/>", true, false)),
            Some((true, "<a/>".into()))
        );
        assert_eq!(decode_utf16(b"<a/>"), None);
        assert_eq!(decode_utf16(&odd), None);
    }

    #[test]
    fn partial_counts_up_to_error() {
        // 닫힌 자식 요소와 그 글자, 오류 앞의 글자 조각까지 센다.
        let (v, p) = scan_bytes_with_partial(b"<a><b>x</b>tail<c>y</a>");
        assert!(matches!(v, Verdict::Defer("mismatch")));
        assert_eq!(
            p,
            PartialCounts {
                root: Some("a".into()),
                elements: 1,
                chars: 6
            }
        );

        // 닫히지 않은 문서: 끝까지의 글자가 남는다.
        let (v, p) = scan_bytes_with_partial(b"<a>hello<b/>world");
        assert!(matches!(v, Verdict::Defer("eof")));
        assert_eq!(
            p,
            PartialCounts {
                root: Some("a".into()),
                elements: 1,
                chars: 10
            }
        );

        // 뿌리 뒤의 쓰레기: 전체 집계가 그대로 남는다.
        let (v, p) = scan_bytes_with_partial(b"<a><b>x</b></a>junk");
        assert!(matches!(v, Verdict::Defer("epilog")));
        assert_eq!(
            p,
            PartialCounts {
                root: Some("a".into()),
                elements: 2,
                chars: 1
            }
        );

        // 금지 글자가 뒤에 있어도 그 앞까지의 집계는 0으로 사라지지 않는다.
        let (v, p) = scan_bytes_with_partial(b"<a><b>x</b>\x02</a>");
        assert!(matches!(v, Verdict::Defer("bad-char")));
        assert_eq!(p.elements, 1);
        assert_eq!(p.chars, 1);

        // 뿌리에 닿기 전 오류는 셀 것이 없다.
        let (v, p) = scan_bytes_with_partial(b"junk<a/>");
        assert!(matches!(v, Verdict::Defer(_)));
        assert_eq!(p, PartialCounts::default());

        // Valid이면 부분 집계가 전체 집계와 같다.
        let (v, p) = scan_bytes_with_partial("<a><b>x</b> y </a>".as_bytes());
        assert!(matches!(
            v,
            Verdict::Valid {
                elements: 2,
                chars: 4,
                ..
            }
        ));
        assert_eq!(
            p,
            PartialCounts {
                root: Some("a".into()),
                elements: 2,
                chars: 4
            }
        );
    }

    #[test]
    fn count_roxml_dom_iterative_and_segments() {
        // 주석은 글자 조각을 끊지 않고, 자식 요소는 끊는다.
        let doc = roxmltree::Document::parse("<a>ab<!--x-->cd<b>e</b>  <c/>fg</a>").unwrap();
        let (mut elements, mut chars) = (0, 0);
        count_roxml_dom(doc.root_element(), &mut elements, &mut chars);
        assert_eq!((elements, chars), (3, 4 + 1 + 2));

        // 깊게 중첩돼도 집계 자체는 호출 스택을 쓰지 않는다.
        // 다만 roxmltree 파싱은 재귀하므로, 시험에서는 스택을 키워 파싱한 뒤 센다.
        let depth = 20_000;
        let mut s = "<a>".repeat(depth);
        s.push('x');
        s.push_str(&"</a>".repeat(depth));
        let s2 = s.clone();
        let counted = std::thread::Builder::new()
            .stack_size(512 << 20)
            .spawn(move || {
                let doc = roxmltree::Document::parse(&s2).unwrap();
                let (mut elements, mut chars) = (0, 0);
                count_roxml_dom(doc.root_element(), &mut elements, &mut chars);
                (elements, chars)
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(counted, (depth as u64, 1));

        // 스캐너 자체도 깊은 중첩을 반복으로 처리한다.
        assert_eq!(valid(s.as_bytes()), ("a".into(), depth as u64, 1));
    }
}
