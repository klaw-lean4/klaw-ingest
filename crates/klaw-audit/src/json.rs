//! 파이썬 `json.dumps(obj, ensure_ascii=False, indent=2)` 와 같은 바이트를 내는 작은 JSON 값.
//! 키 순서는 넣은 순서(파이썬 dict 삽입 순서)를 그대로 지킨다.

use std::fmt::Write;

pub enum J {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    Arr(Vec<J>),
    Obj(Vec<(String, J)>),
}

static NULL: J = J::Null;

impl J {
    pub fn obj(kv: Vec<(&str, J)>) -> J {
        J::Obj(kv.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }
    pub fn get(&self, key: &str) -> &J {
        if let J::Obj(kv) = self {
            for (k, v) in kv {
                if k == key {
                    return v;
                }
            }
        }
        &NULL
    }
    pub fn get_int(&self, key: &str) -> i64 {
        match self.get(key) {
            J::Int(n) => *n,
            _ => 0,
        }
    }
    pub fn pretty(&self) -> String {
        let mut s = String::new();
        self.write(&mut s, Some(0));
        s
    }
    pub fn compact(&self) -> String {
        let mut s = String::new();
        self.write(&mut s, None);
        s
    }

    /// indent=None 이면 파이썬 기본 구분자(", ", ": "), 아니면 indent=2 와 (",", ": ").
    fn write(&self, s: &mut String, level: Option<usize>) {
        match self {
            J::Null => s.push_str("null"),
            J::Bool(b) => s.push_str(if *b { "true" } else { "false" }),
            J::Int(n) => write!(s, "{n}").unwrap(),
            J::Str(t) => esc(s, t),
            J::Arr(a) => {
                if a.is_empty() {
                    s.push_str("[]");
                    return;
                }
                s.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        s.push_str(if level.is_some() { "," } else { ", " });
                    }
                    nl(s, level.map(|l| l + 1));
                    v.write(s, level.map(|l| l + 1));
                }
                nl(s, level);
                s.push(']');
            }
            J::Obj(kv) => {
                if kv.is_empty() {
                    s.push_str("{}");
                    return;
                }
                s.push('{');
                for (i, (k, v)) in kv.iter().enumerate() {
                    if i > 0 {
                        s.push_str(if level.is_some() { "," } else { ", " });
                    }
                    nl(s, level.map(|l| l + 1));
                    esc(s, k);
                    s.push_str(": ");
                    v.write(s, level.map(|l| l + 1));
                }
                nl(s, level);
                s.push('}');
            }
        }
    }
}

fn nl(s: &mut String, level: Option<usize>) {
    if let Some(l) = level {
        s.push('\n');
        for _ in 0..l * 2 {
            s.push(' ');
        }
    }
}

/// 파이썬 json 의 ensure_ascii=False 문자열 이스케이프.
fn esc(s: &mut String, t: &str) {
    s.push('"');
    for c in t.chars() {
        match c {
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            '\n' => s.push_str("\\n"),
            '\r' => s.push_str("\\r"),
            '\t' => s.push_str("\\t"),
            '\u{8}' => s.push_str("\\b"),
            '\u{c}' => s.push_str("\\f"),
            c if (c as u32) < 0x20 => write!(s, "\\u{:04x}", c as u32).unwrap(),
            c => s.push(c),
        }
    }
    s.push('"');
}

/// JSONL 한 줄이 공백 제외 최상위 RFC 8259 JSON 객체(`{...}`)인지 검사한다 (#608).
///
/// 추가로 같은 객체 안의 중복 키(이스케이프를 풀어 비교, #748)와 짝 없는
/// 서로게이트(`\uD800`~`\uDFFF` 단독 사용)를 거부한다. 중첩은 재귀 대신
/// 명시적 스택으로 읽으므로 임의의 깊이 상한이 없고, 깊이만큼 스택
/// 프레임이 쌓이지도 않는다.
pub fn is_valid_json_object_line(line: &str) -> bool {
    use std::collections::HashSet;

    /// 열려 있는 컨테이너. 객체는 그 객체 안에서 이미 본 키(풀어낸 바이트)를
    /// 들고 있어 중복 키를 객체 단위로만 거부한다.
    enum Frame {
        Obj(HashSet<Vec<u8>>),
        Arr,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum State {
        /// 값을 읽을 차례.
        Value,
        /// 객체를 막 열었다. `}`(빈 객체)나 첫 키가 온다.
        ObjFirst,
        /// 객체에서 쉼표 뒤. 키가 반드시 온다.
        ObjKey,
        /// 배열을 막 열었다. `]`(빈 배열)나 첫 값이 온다.
        ArrFirst,
        /// 값을 하나 다 읽었다. 쉼표나 닫는 괄호가 온다.
        AfterValue,
    }

    struct Jr<'a> {
        b: &'a [u8],
        i: usize,
    }
    impl<'a> Jr<'a> {
        fn ws(&mut self) {
            while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\r' | b'\n') {
                self.i += 1;
            }
        }
        fn eat(&mut self, c: u8) -> bool {
            if self.b.get(self.i) == Some(&c) {
                self.i += 1;
                true
            } else {
                false
            }
        }
        /// `\u` 뒤 4자리 16진수를 읽는다. 호출 전에 `\u`까지 소비돼 있어야 한다.
        fn hex4(&mut self) -> Option<u32> {
            let digits = self.b.get(self.i..self.i + 4)?;
            if !digits.iter().all(|x| x.is_ascii_hexdigit()) {
                return None;
            }
            let mut v = 0u32;
            for &d in digits {
                v = v * 16 + (d as char).to_digit(16).unwrap();
            }
            self.i += 4;
            Some(v)
        }
        /// 문자열 리터럴을 읽는다. `out`이 있으면 이스케이프를 푼 UTF-8
        /// 바이트를 채운다(키 중복 비교용). 짝 없는 서로게이트는 거부한다.
        fn str_lit(&mut self, mut out: Option<&mut Vec<u8>>) -> bool {
            if !self.eat(b'"') {
                return false;
            }
            while self.i < self.b.len() {
                let c = self.b[self.i];
                if c == b'"' {
                    self.i += 1;
                    return true;
                }
                if c < 0x20 {
                    return false;
                }
                if c != b'\\' {
                    // 입력이 &str 이므로 원문 바이트를 그대로 복사해도 UTF-8이 유지된다.
                    if let Some(o) = out.as_deref_mut() {
                        o.push(c);
                    }
                    self.i += 1;
                    continue;
                }
                self.i += 1;
                let Some(&esc) = self.b.get(self.i) else {
                    return false;
                };
                self.i += 1;
                let decoded: char = match esc {
                    b'"' => '"',
                    b'\\' => '\\',
                    b'/' => '/',
                    b'b' => '\u{8}',
                    b'f' => '\u{c}',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    b'u' => {
                        let Some(code) = self.hex4() else {
                            return false;
                        };
                        if (0xD800..0xDC00).contains(&code) {
                            // 상위 서로게이트: 바로 뒤에 \uDC00~\uDFFF 가 와야 한다.
                            if self.b.get(self.i) != Some(&b'\\')
                                || self.b.get(self.i + 1) != Some(&b'u')
                            {
                                return false;
                            }
                            self.i += 2;
                            let Some(low) = self.hex4() else {
                                return false;
                            };
                            if !(0xDC00..0xE000).contains(&low) {
                                return false;
                            }
                            let scalar = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                            match char::from_u32(scalar) {
                                Some(ch) => ch,
                                None => return false,
                            }
                        } else if (0xDC00..0xE000).contains(&code) {
                            // 짝 없는 하위 서로게이트.
                            return false;
                        } else {
                            match char::from_u32(code) {
                                Some(ch) => ch,
                                None => return false,
                            }
                        }
                    }
                    _ => return false,
                };
                if let Some(o) = out.as_deref_mut() {
                    let mut buf = [0u8; 4];
                    o.extend_from_slice(decoded.encode_utf8(&mut buf).as_bytes());
                }
            }
            false
        }
        fn num(&mut self) -> bool {
            if self.b.get(self.i) == Some(&b'-') {
                self.i += 1;
            }
            match self.b.get(self.i) {
                Some(b'0') => self.i += 1,
                Some(b'1'..=b'9') => {
                    self.i += 1;
                    while self.b.get(self.i).is_some_and(|c| c.is_ascii_digit()) {
                        self.i += 1;
                    }
                }
                _ => return false,
            }
            if self.b.get(self.i) == Some(&b'.') {
                self.i += 1;
                let st = self.i;
                while self.b.get(self.i).is_some_and(|c| c.is_ascii_digit()) {
                    self.i += 1;
                }
                if self.i == st {
                    return false;
                }
            }
            if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
                self.i += 1;
                if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                    self.i += 1;
                }
                let st = self.i;
                while self.b.get(self.i).is_some_and(|c| c.is_ascii_digit()) {
                    self.i += 1;
                }
                if self.i == st {
                    return false;
                }
            }
            true
        }
        /// 스칼라 값(문자열·숫자·리터럴)을 읽는다. 컨테이너 시작은 호출자가 맡는다.
        fn scalar(&mut self) -> bool {
            match self.b.get(self.i) {
                Some(b'"') => self.str_lit(None),
                Some(b'-' | b'0'..=b'9') => self.num(),
                Some(b't') if self.b[self.i..].starts_with(b"true") => {
                    self.i += 4;
                    true
                }
                Some(b'f') if self.b[self.i..].starts_with(b"false") => {
                    self.i += 5;
                    true
                }
                Some(b'n') if self.b[self.i..].starts_with(b"null") => {
                    self.i += 4;
                    true
                }
                _ => false,
            }
        }
    }

    let mut r = Jr {
        b: line.as_bytes(),
        i: 0,
    };
    r.ws();
    // 최상위는 객체여야 한다.
    if !r.eat(b'{') {
        return false;
    }
    let mut stack: Vec<Frame> = vec![Frame::Obj(HashSet::new())];
    let mut state = State::ObjFirst;
    loop {
        r.ws();
        match state {
            State::Value => match r.b.get(r.i) {
                Some(b'{') => {
                    r.i += 1;
                    stack.push(Frame::Obj(HashSet::new()));
                    state = State::ObjFirst;
                }
                Some(b'[') => {
                    r.i += 1;
                    stack.push(Frame::Arr);
                    state = State::ArrFirst;
                }
                _ => {
                    if !r.scalar() {
                        return false;
                    }
                    state = State::AfterValue;
                }
            },
            State::ObjFirst => {
                if r.eat(b'}') {
                    stack.pop();
                    state = State::AfterValue;
                } else {
                    state = State::ObjKey;
                    continue;
                }
            }
            State::ObjKey => {
                let mut key = Vec::new();
                if !r.str_lit(Some(&mut key)) {
                    return false;
                }
                match stack.last_mut() {
                    Some(Frame::Obj(keys)) => {
                        if !keys.insert(key) {
                            return false;
                        }
                    }
                    _ => return false,
                }
                r.ws();
                if !r.eat(b':') {
                    return false;
                }
                state = State::Value;
            }
            State::ArrFirst => {
                if r.eat(b']') {
                    stack.pop();
                    state = State::AfterValue;
                } else {
                    state = State::Value;
                    continue;
                }
            }
            State::AfterValue => match stack.last() {
                None => return r.i == r.b.len(),
                Some(Frame::Obj(_)) => {
                    if r.eat(b',') {
                        state = State::ObjKey;
                    } else if r.eat(b'}') {
                        stack.pop();
                    } else {
                        return false;
                    }
                }
                Some(Frame::Arr) => {
                    if r.eat(b',') {
                        state = State::Value;
                    } else if r.eat(b']') {
                        stack.pop();
                    } else {
                        return false;
                    }
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_valid_json_object_line as valid;

    #[test]
    fn basic_objects() {
        assert!(valid("{}"));
        assert!(valid(
            r#"{"a":1,"b":[true,false,null,-0.5e+10],"c":{"d":"e"}}"#
        ));
        assert!(valid("  { \"a\" : \"b\" }\t"));
        assert!(!valid(""));
        assert!(!valid("[]"));
        assert!(!valid(r#"{"a":1} trailing"#));
        assert!(!valid(r#"{"a":1,}"#));
        assert!(!valid(r#"{"a":[1,]}"#));
        assert!(!valid(r#"{"a":01}"#));
        assert!(!valid(r#"{"a":tru}"#));
        assert!(!valid("{'a':1}"));
        assert!(!valid(r#"{"a" 1}"#));
    }

    #[test]
    fn duplicate_keys_rejected() {
        assert!(!valid(r#"{"a":1,"a":2}"#));
        // 이스케이프를 푼 뒤 같아지는 키도 중복이다.
        assert!(!valid(r#"{"a":1,"\u0061":2}"#));
        assert!(!valid(r#"{"a/b":1,"a\/b":2}"#));
        assert!(!valid("{\"a\\nb\":1,\"a\\u000ab\":2}"));
        assert!(!valid("{\"é\":1,\"\\u00e9\":2}"));
        // 서로게이트 쌍으로 쓴 키와 원문 문자로 쓴 키도 같다.
        assert!(!valid("{\"😀\":1,\"\\ud83d\\ude00\":2}"));
        // 중첩 객체 안의 중복도 거부한다.
        assert!(!valid(r#"{"a":{"b":1,"b":2}}"#));
        assert!(!valid(r#"{"a":[{"b":1,"b":2}]}"#));
    }

    #[test]
    fn same_key_in_different_objects_allowed() {
        assert!(valid(r#"{"a":{"a":1},"b":{"a":2}}"#));
        assert!(valid(r#"{"a":[{"b":1},{"b":2}]}"#));
        assert!(valid(r#"{"a":1,"b":{"a":2}}"#));
    }

    #[test]
    fn unpaired_surrogates_rejected() {
        // 값 자리.
        assert!(!valid(r#"{"a":"\ud800"}"#));
        assert!(!valid(r#"{"a":"\udbff"}"#));
        assert!(!valid(r#"{"a":"\udc00"}"#));
        assert!(!valid(r#"{"a":"\udfff"}"#));
        assert!(!valid(r#"{"a":"\ud800A"}"#));
        assert!(!valid(r#"{"a":"\ud800\n"}"#));
        assert!(!valid(r#"{"a":"\ud800\u0041"}"#));
        assert!(!valid(r#"{"a":"x\udc00y"}"#));
        // 키 자리.
        assert!(!valid(r#"{"\ud800":1}"#));
        assert!(!valid(r#"{"\udc00":1}"#));
        assert!(!valid(r#"{"\ud800x":1}"#));
        // 중첩 안에서도 거부한다.
        assert!(!valid(r#"{"a":["\ud800"]}"#));
    }

    #[test]
    fn paired_surrogates_accepted() {
        assert!(valid(r#"{"a":"\ud83d\ude00"}"#));
        assert!(valid(r#"{"\ud83d\ude00":1}"#));
        assert!(valid(r#"{"a":"\ud800\udc00\udbff\udfff"}"#));
        // 서로게이트 경계 바로 밖의 코드 포인트는 정상이다.
        assert!(valid(r#"{"a":"\ud7ff\ue000"}"#));
    }

    #[test]
    fn deep_nesting_accepted() {
        // 예전 깊이 상한(128)을 넘는 중첩도 유효하면 받아들인다.
        for depth in [129usize, 1_000, 10_000] {
            let obj = format!("{}\"v\"{}", "{\"a\":".repeat(depth), "}".repeat(depth));
            assert!(valid(&obj), "object depth {depth}");
            let arr = format!("{{\"a\":{}1{}}}", "[".repeat(depth), "]".repeat(depth));
            assert!(valid(&arr), "array depth {depth}");
            let mixed = format!(
                "{{\"a\":{}1{}}}",
                "[{\"a\":".repeat(depth),
                "}]".repeat(depth)
            );
            assert!(valid(&mixed), "mixed depth {depth}");
        }
        // 깊이 중첩됐어도 닫히지 않으면 거부한다.
        let unclosed = format!("{}\"v\"{}", "{\"a\":".repeat(1_000), "}".repeat(999));
        assert!(!valid(&unclosed));
    }
}
