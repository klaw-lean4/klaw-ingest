//! lxml ElementTree 가 보여 주는 만큼만 담은 작은 DOM.
//!
//! 노드는 문서 순서로 한 배열에 들어가므로 자손은 `i+1..end` 구간이다.
//! 노드 종류는 요소, 글(Text 와 CDATA 를 이어 붙인 것), 그 밖(주석·처리명령)이다.
//! 요소의 첫 자식 자리에 있는 글(lxml `.text`)은 `El::text()` 가 읽는다.
//! 요소 뒤에 이어지는 글(tail)은 별개의 글 노드로 남기고 `El::full_text()` 가 자손 글과 함께 읽는다(#843).
//! 기존 소비자는 자식 중 요소만 보므로(`children()`·`descendants()`+`is_tag`) 글 노드가 하나 더 있어도 결과가 같다.
//! lxml 의 `.text` 는 첫 자식 노드(요소·주석·처리명령) 앞의 글이므로 "그 밖" 노드도 남긴다.
//!
//! 기본은 quick-xml 로 읽는다(빠름). DOCTYPE 이 있으면(내부 엔티티 정의가 있을 수 있다)
//! roxmltree 로 읽는다. `strict` 면 늘 roxmltree 로 읽는다: roxmltree 는 XML 1.0 적격성
//! (허용 글자, 속성 중복 등)을 libxml2 처럼 엄격히 따지고, quick-xml 은 덜 따진다.

use std::borrow::Cow;
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Elem,
    Text,
    Other,
}

struct N<'a> {
    kind: Kind,
    /// 요소 이름 (이름공간이 있으면 lxml 태그가 "{ns}이름" 이라 어떤 태그와도 같지 않다 → ns = true)
    name: u32,
    ns: bool,
    text: Cow<'a, str>,
    first_child: u32,
    next_sibling: u32,
    /// 자손 구간 끝 (배타)
    end: u32,
}

const NONE: u32 = u32::MAX;

pub struct Dom<'a> {
    nodes: Vec<N<'a>>,
    /// 요소 이름표 (이름은 몇십 가지뿐이라 노드마다 들고 있지 않는다)
    names: Vec<String>,
}

#[derive(Clone, Copy)]
pub struct El<'d, 'a> {
    dom: &'d Dom<'a>,
    i: u32,
}

impl<'d, 'a> El<'d, 'a> {
    fn n(&self) -> &'d N<'a> {
        &self.dom.nodes[self.i as usize]
    }
    pub fn is_elem(&self) -> bool {
        self.n().kind == Kind::Elem
    }
    pub fn is_tag(&self, tag: &str) -> bool {
        let n = self.n();
        n.kind == Kind::Elem && !n.ns && self.dom.names[n.name as usize] == tag
    }
    pub fn tag_in(&self, tags: &[&str]) -> bool {
        let n = self.n();
        n.kind == Kind::Elem && !n.ns && tags.contains(&self.dom.names[n.name as usize].as_str())
    }
    /// 직계 자식 (모든 종류)
    pub fn children(self) -> impl Iterator<Item = El<'d, 'a>> {
        let dom = self.dom;
        let mut c = self.n().first_child;
        std::iter::from_fn(move || {
            if c == NONE {
                return None;
            }
            let e = El { dom, i: c };
            c = dom.nodes[c as usize].next_sibling;
            Some(e)
        })
    }
    /// 자기 자신과 자손, 문서 순서 (lxml `iter()`)
    pub fn descendants(self) -> impl Iterator<Item = El<'d, 'a>> {
        let dom = self.dom;
        (self.i..self.n().end).map(move |i| El { dom, i })
    }
    /// lxml `.text`: 첫 자식이 글이면 그 글. 빈 글은 None 과 같이 다룬다(파이썬에서 둘 다 거짓).
    pub fn text(self) -> Option<&'d str> {
        let c = self.n().first_child;
        if c == NONE {
            return None;
        }
        let n = &self.dom.nodes[c as usize];
        if n.kind == Kind::Text && !n.text.is_empty() {
            Some(&n.text)
        } else {
            None
        }
    }
    /// 요소 자신과 자손의 모든 글 노드를 문서 순서대로 이어 붙인다. 요소 안 하위 요소 뒤의 글(tail)도
    /// 포함한다 (lxml `itertext()`). 하위 요소 경계 뒤의 숫자 치환 같은 글을 잃지 않기 위한 것이다(#843).
    pub fn full_text(self) -> String {
        let mut out = String::new();
        for i in self.i..self.n().end {
            let n = &self.dom.nodes[i as usize];
            if n.kind == Kind::Text {
                out.push_str(&n.text);
            }
        }
        out
    }
}

struct Builder<'a> {
    nodes: Vec<N<'a>>,
    /// 열린 요소들
    stack: Vec<u32>,
    /// 각 열린 요소의 마지막 자식
    last: Vec<u32>,
    root_done: bool,
    names: Vec<String>,
    name_ids: std::collections::HashMap<Box<[u8]>, u32, std::hash::BuildHasherDefault<Fnv>>,
}

impl<'a> Builder<'a> {
    fn new() -> Self {
        Builder { nodes: Vec::with_capacity(1024), stack: Vec::new(), last: Vec::new(), root_done: false, names: Vec::new(), name_ids: Default::default() }
    }
    fn intern(&mut self, name: &[u8]) -> Result<u32, String> {
        if let Some(&i) = self.name_ids.get(name) {
            return Ok(i);
        }
        let s = std::str::from_utf8(name).map_err(|e| format!("XMLSyntaxError: {}", e))?.to_string();
        let i = self.names.len() as u32;
        self.names.push(s);
        self.name_ids.insert(name.into(), i);
        Ok(i)
    }
    fn push(&mut self, kind: Kind, name: u32, ns: bool, text: Cow<'a, str>) -> u32 {
        let i = self.nodes.len() as u32;
        self.nodes.push(N { kind, name, ns, text, first_child: NONE, next_sibling: NONE, end: i + 1 });
        if let Some(&p) = self.stack.last() {
            let l = self.last.last_mut().unwrap();
            if *l == NONE {
                self.nodes[p as usize].first_child = i;
            } else {
                self.nodes[*l as usize].next_sibling = i;
            }
            *l = i;
        }
        i
    }
    fn open(&mut self, name: u32, ns: bool) -> Result<(), String> {
        if self.stack.is_empty() && self.root_done {
            return Err("XMLSyntaxError: Extra content at the end of the document".into());
        }
        let i = self.push(Kind::Elem, name, ns, Cow::Borrowed(""));
        self.stack.push(i);
        self.last.push(NONE);
        Ok(())
    }
    fn close(&mut self) {
        let i = self.stack.pop().unwrap();
        self.last.pop();
        self.nodes[i as usize].end = self.nodes.len() as u32;
        if self.stack.is_empty() {
            self.root_done = true;
        }
    }
    /// 글: 앞 형제가 글이면 이어 붙인다 (Text 와 CDATA 가 섞여도 lxml 은 한 덩이다)
    fn text(&mut self, t: Cow<'a, str>) -> Result<(), String> {
        if self.stack.is_empty() {
            // 루트 밖의 글은 공백만 허용
            if t.chars().all(|c| matches!(c, ' ' | '\t' | '\n' | '\r')) {
                return Ok(());
            }
            return Err("XMLSyntaxError: text outside the root element".into());
        }
        if t.is_empty() {
            return Ok(());
        }
        let l = *self.last.last().unwrap();
        if l != NONE && self.nodes[l as usize].kind == Kind::Text {
            let prev = &mut self.nodes[l as usize].text;
            prev.to_mut().push_str(&t);
            return Ok(());
        }
        // 앞에 요소·주석이 있으면 이 글은 그 노드의 tail 이다. 별개의 글 노드로 남겨 `El::full_text()` 가 읽게 한다(#843).
        // `El::text()` 는 첫 자식만 보므로 다른 소비자의 결과는 바뀌지 않는다.
        self.push(Kind::Text, 0, false, t);
        Ok(())
    }
    fn other(&mut self) {
        if !self.stack.is_empty() {
            self.push(Kind::Other, 0, false, Cow::Borrowed(""));
        }
    }
    fn finish(self) -> Result<Dom<'a>, String> {
        if !self.stack.is_empty() {
            return Err("XMLSyntaxError: Premature end of data".into());
        }
        if self.nodes.is_empty() {
            return Err("XMLSyntaxError: Document is empty".into());
        }
        Ok(Dom { nodes: self.nodes, names: self.names })
    }
}

impl<'a> Dom<'a> {
    pub fn root<'d>(&'d self) -> El<'d, 'a> {
        El { dom: self, i: 0 }
    }

    /// `s` 는 디코드하고 줄끝을 정규화한 글 (`normalize_eol`).
    pub fn parse(s: &'a str, strict: bool) -> Result<Dom<'a>, String> {
        if strict || has_doctype(s) {
            return Self::parse_rox_checked(s);
        }
        Self::parse_quick(s)
    }

    /// roxmltree 경로에 들어가기 전에 중첩 깊이 상한을 확인한다(#763).
    /// `parse_quick` 이 처리는 중 `Event::DocType` 을 만나면 루트 앞의 DOCTYPE 이 아니어도
    /// 이 경로로 넘어오므로, 어느 쪽에서 들어와도 같은 상한을 받아야 한다(#15).
    fn parse_rox_checked(s: &'a str) -> Result<Dom<'a>, String> {
        let d = nesting_depth(s);
        if d > MAX_DEPTH {
            return Err(format!("XMLSyntaxError: document is nested too deeply (depth {d} > {MAX_DEPTH})"));
        }
        with_big_stack(d, || Self::parse_rox(s))
    }

    fn parse_quick(s: &'a str) -> Result<Dom<'a>, String> {
        use quick_xml::events::Event;
        fn err(e: &dyn std::fmt::Display) -> String {
            format!("XMLSyntaxError: {}", e)
        }
        // XML 1.0 Char 가 아닌 글자 (C0 제어 문자, U+FFFE, U+FFFF) 는 어디에 있든 lxml 이 거부한다
        if let Some(c) = bad_char(s.as_bytes()) {
            return Err(format!("XMLSyntaxError: invalid char U+{:04X}", c));
        }
        let mut rd = quick_xml::Reader::from_str(s);
        rd.config_mut().check_end_names = true;
        rd.config_mut().check_comments = true;
        let mut b = Builder::new();
        // 열린 요소마다 기본 이름공간이 켜져 있는지
        let mut def_ns: Vec<bool> = Vec::new();
        // 선언된 접두어 (선언한 요소의 깊이, 접두어). 접두어 이름공간은 드물다
        let mut prefixes: Vec<(usize, Vec<u8>)> = Vec::new();
        let open_el = |b: &mut Builder<'a>,
                       e: &quick_xml::events::BytesStart<'a>,
                       def_ns: &mut Vec<bool>,
                       prefixes: &mut Vec<(usize, Vec<u8>)>|
         -> Result<(), String> {
            let depth = def_ns.len();
            let mut dflt = *def_ns.last().unwrap_or(&false);
            for a in e.attributes() {
                let a = a.map_err(|x| err(&x))?;
                if a.value.contains('<') {
                    return Err("XMLSyntaxError: Unescaped '<' not allowed in attributes values".into());
                }
                // 속성값도 본문과 같은 기준으로 본다: 정의되지 않은 엔티티와 비허용 문자 참조를 거부한다(#763).
                let raw: &str = &a.value;
                let un = quick_xml::escape::unescape(raw).map_err(|x| err(&x))?;
                if matches!(un, Cow::Owned(_)) && !un.chars().all(is_xml_char) {
                    return Err("XMLSyntaxError: xmlParseCharRef: invalid xmlChar value".into());
                }
                let k = a.key.as_ref();
                if k == "xmlns" {
                    dflt = !a.value.is_empty();
                } else if let Some(p) = k.strip_prefix("xmlns:") {
                    // 접두어에 건 이름공간은 비울 수 없다(`xmlns:p=""`). 기본 이름공간(`xmlns=""`)만 끌 수 있다.
                    if a.value.is_empty() {
                        return Err("XMLSyntaxError: Empty XML namespace is not allowed".into());
                    }
                    prefixes.push((depth, p.as_bytes().to_vec()));
                }
            }
            let name = e.name();
            let name = name.as_ref().as_bytes();
            let colon = name.iter().position(|&c| c == b':');
            if let Some(i) = colon {
                let p = &name[..i];
                if p != b"xml" && !prefixes.iter().any(|(_, q)| q.as_slice() == p) {
                    return Err("XMLSyntaxError: Namespace prefix is not defined".into());
                }
            }
            let ns = dflt || colon.is_some();
            let id = b.intern(name)?;
            def_ns.push(dflt);
            b.open(id, ns)
        };
        let close = |b: &mut Builder<'a>, def_ns: &mut Vec<bool>, prefixes: &mut Vec<(usize, Vec<u8>)>| {
            def_ns.pop();
            let d = def_ns.len();
            while prefixes.last().map_or(false, |(x, _)| *x >= d) {
                prefixes.pop();
            }
            b.close();
        };
        loop {
            match rd.read_event().map_err(|e| err(&e))? {
                Event::Start(e) => open_el(&mut b, &e, &mut def_ns, &mut prefixes)?,
                Event::Empty(e) => {
                    open_el(&mut b, &e, &mut def_ns, &mut prefixes)?;
                    close(&mut b, &mut def_ns, &mut prefixes);
                }
                Event::End(_) => {
                    if b.stack.is_empty() {
                        return Err("XMLSyntaxError: unexpected end tag".into());
                    }
                    close(&mut b, &mut def_ns, &mut prefixes);
                }
                Event::Text(t) => {
                    let raw = t.into_inner();
                    if raw.contains("]]>") {
                        return Err("XMLSyntaxError: Sequence ']]>' not allowed in content".into());
                    }
                    let u = match raw {
                        Cow::Borrowed(x) => quick_xml::escape::unescape(x).map_err(|e| err(&e))?,
                        Cow::Owned(x) => Cow::Owned(quick_xml::escape::unescape(&x).map_err(|e| err(&e))?.into_owned()),
                    };
                    // 문자 참조가 푼 글자도 XML Char 여야 한다 (&#1; 같은 것은 lxml 이 거부한다)
                    if matches!(u, Cow::Owned(_)) && !u.chars().all(is_xml_char) {
                        return Err("XMLSyntaxError: xmlParseCharRef: invalid xmlChar value".into());
                    }
                    b.text(u)?;
                }
                Event::GeneralRef(r) => {
                    // quick-xml 0.42 부터 엔티티·문자 참조는 Text 와 분리된 GeneralRef 로 온다.
                    // 정의된 다섯 엔티티와 XML Char 인 문자 참조만 허용한다(lxml 적격성과 같다).
                    let u: Cow<'a, str> = if r.is_char_ref() {
                        let ch = match r.resolve_char_ref() {
                            Ok(Some(c)) => c,
                            Ok(None) => return Err("XMLSyntaxError: xmlParseCharRef: invalid xmlChar value".into()),
                            Err(e) => return Err(format!("XMLSyntaxError: {}", e)),
                        };
                        if !is_xml_char(ch) {
                            return Err("XMLSyntaxError: xmlParseCharRef: invalid xmlChar value".into());
                        }
                        Cow::Owned(ch.to_string())
                    } else {
                        match quick_xml::escape::resolve_predefined_entity(r.as_ref()) {
                            Some(v) => Cow::Borrowed(v),
                            None => return Err(format!("XMLSyntaxError: unrecognized entity `{}`", r.as_ref())),
                        }
                    };
                    b.text(u)?;
                }
                Event::CData(t) => {
                    if b.stack.is_empty() {
                        return Err("XMLSyntaxError: CDATA outside the root element".into());
                    }
                    b.text(t.into_inner())?;
                }
                Event::Comment(_) | Event::PI(_) => b.other(),
                Event::Decl(_) => {}
                Event::DocType(_) => return Self::parse_rox_checked(s),
                Event::Eof => break,
            }
        }
        b.finish()
    }

    fn parse_rox(s: &'a str) -> Result<Dom<'a>, String> {
        let opt = roxmltree::ParsingOptions { allow_dtd: true, nodes_limit: u32::MAX, entity_resolver: None };
        let doc = roxmltree::Document::parse_with_options(s, opt).map_err(|e| format!("XMLSyntaxError: {}", e))?;
        let mut b = Builder::new();
        // 깊은 중첩은 `MAX_DEPTH` 가 먼저 거부하므로(roxmltree 해석기 자체가 재귀다) 이 재귀는 1024 겹을 넘지 않는다.
        fn walk<'a>(b: &mut Builder<'a>, n: roxmltree::Node) -> Result<(), String> {
            for c in n.children() {
                if c.is_element() {
                    let ns = c.tag_name().namespace().map_or(false, |u| !u.is_empty());
                    let id = b.intern(c.tag_name().name().as_bytes())?;
                    b.open(id, ns)?;
                    walk(b, c)?;
                    b.close();
                } else if c.is_text() {
                    b.text(Cow::Owned(c.text().unwrap_or("").to_string()))?;
                } else {
                    b.other();
                }
            }
            Ok(())
        }
        let r = doc.root_element();
        let id = b.intern(r.tag_name().name().as_bytes())?;
        b.open(id, r.tag_name().namespace().map_or(false, |u| !u.is_empty()))?;
        walk(&mut b, r)?;
        b.close();
        b.finish()
    }
}

/// 글 전체에서 XML Char 가 아닌 첫 글자 (바이트로 본다: C0 제어 문자와 U+FFFE/U+FFFF = EF BF BE/BF)
fn bad_char(b: &[u8]) -> Option<u32> {
    // 거의 늘 깨끗하므로 먼저 분기 없는 훑기(벡터화된다)로 있는지만 본다
    let ctl = b.chunks(4096).any(|ch| ch.iter().fold(false, |acc, &c| acc | ((c < 0x20) & (c != b'\t') & (c != b'\n') & (c != b'\r'))));
    let ef = b.chunks(4096).any(|ch| ch.iter().fold(false, |acc, &c| acc | (c == 0xEF)));
    if !ctl && !ef {
        return None;
    }
    if ctl {
        if let Some(&c) = b.iter().find(|&&c| c < 0x20 && !matches!(c, b'\t' | b'\n' | b'\r')) {
            return Some(c as u32);
        }
    }
    // U+FFFE, U+FFFF 만 찾는다: EF BF 뒤에 BE/BF
    b.windows(3).find(|w| w[0] == 0xEF && w[1] == 0xBF && (w[2] == 0xBE || w[2] == 0xBF)).map(|w| 0xFFFE + (w[2] - 0xBE) as u32)
}

/// XML 1.0 Char
pub(crate) fn is_xml_char(c: char) -> bool {
    matches!(c as u32, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
}

/// roxmltree 로 읽을 때 허용하는 가장 깊은 중첩. roxmltree 의 해석기가 재귀라, 이보다 깊으면
/// 스택이 넘쳐 프로세스가 중단된다(3만 겹에서 확인). 그래서 풀기 전에 깊이를 재어 명시 오류로 거부한다(#763).
pub(crate) const MAX_DEPTH: usize = 1024;

/// 깊이가 크면 큰 스택 스레드에서 실행한다. `MAX_DEPTH`(1024) 안이라도 debug 프로파일의
/// 작은 스레드 스택(2MiB)에서는 roxmltree 재귀가 먼저 넘칠 수 있어(#15 validNB), 상한 검사를
/// 통과한 문서가 스택 크기에 따라 중단되는 일을 막는다. 얕은 문서는 그대로 실행한다.
pub(crate) fn with_big_stack<T: Send>(depth: usize, f: impl FnOnce() -> T + Send) -> T {
    if depth <= 256 {
        return f();
    }
    let f = std::sync::Mutex::new(Some(f));
    std::thread::scope(|scope| {
        let x = match std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn_scoped(scope, || f.lock().unwrap().take().unwrap()())
        {
            Ok(h) => match h.join() {
                Ok(v) => v,
                Err(e) => std::panic::resume_unwind(e),
            },
            // 스레드를 못 만들면 원래 스레드에서라도 시도한다(깊이 상한은 이미 통과했다).
            Err(_) => f.lock().unwrap().take().unwrap()(),
        };
        x
    })
}

/// DOCTYPE 선언 하나를 roxmltree 의 토큰화와 같은 방식으로 건너뛰고, 내부 부분집합의
/// 일반 엔티티 정의를 모은다. 반환값은 선언 끝 다음 위치다.
///
/// 선언 종류마다 따옴표 취급이 다르다(#15 BLK-3): `<!ENTITY` 값은 따옴표 리터럴이라
/// 그 안의 `>`·`]>` 가 선언을 끝내지 않지만, `<!ELEMENT`·`<!ATTLIST`·`<!NOTATION` 은
/// roxmltree 가 따옴표를 보지 않고 첫 `>` 에서 선언을 끝낸다. 스캐너가 실제 파서보다
/// 더 건너뛰면 그 뒤 본문이 깊이 계산에서 사라져 상한을 우회한다.
fn scan_doctype<'a>(s: &'a str, start: usize, entities: &mut HashMap<String, &'a str>) -> usize {
    let b = s.as_bytes();
    let mut i = start + "<!DOCTYPE".len();
    // 내부 부분집합 `[` 또는 선언 끝 `>` 까지: SYSTEM/PUBLIC 리터럴의 따옴표는 지킨다.
    let mut quote = 0u8;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == quote {
                quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'[' {
            break;
        } else if c == b'>' {
            return i + 1;
        }
        i += 1;
    }
    if i >= b.len() {
        return b.len();
    }
    i += 1; // '['
    while i < b.len() {
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        let rest = &s[i..];
        if rest.starts_with(']') {
            // 부분집합 뒤에는 공백과 `>` 만 온다.
            return match rest.find('>') {
                Some(p) => i + p + 1,
                None => b.len(),
            };
        }
        if rest.starts_with("<!--") {
            i += rest[4..].find("-->").map_or(rest.len(), |p| 4 + p + 3);
            continue;
        }
        if rest.starts_with("<?") {
            i += rest[2..].find("?>").map_or(rest.len(), |p| 2 + p + 2);
            continue;
        }
        if rest.starts_with("<!ENTITY") && matches!(b.get(i + 8), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            i = scan_entity_decl(s, i + 8, entities);
            continue;
        }
        if rest.starts_with("<!") {
            // ELEMENT/ATTLIST/NOTATION 등: roxmltree 처럼 따옴표를 보지 않고 첫 `>` 에서 끝낸다.
            i += rest.find('>').map_or(rest.len(), |p| p + 1);
            continue;
        }
        // 파라미터 엔티티 참조(`%pe;`) 등 그 밖의 토큰: roxmltree 가 거부하는 자리라
        // 깊이에 영향이 없다. 한 글자씩 전진해 무한 루프만 피한다.
        i += rest.chars().next().map_or(1, |c| c.len_utf8());
    }
    b.len()
}

/// `<!ENTITY` 뒤부터 선언 끝까지 읽어 내부 엔티티 값(따옴표 리터럴)을 모은다.
/// roxmltree 는 파라미터 엔티티 선언(`<!ENTITY % pe "...">`)도 일반 엔티티와 같은
/// 이름공간에 적재해 본문 `&pe;` 참조 시 확장하므로, `%` 선언도 같은 방식으로 모은다
/// (#15 gemini 검증). 엔티티 값 안 `%pe;` 참조 자체는 확장하지 않고 글자로 남긴다.
/// 외부 엔티티는 본문 요소로 확장되지 않으므로 모으지 않는다.
/// 같은 이름이 다시 정의되면 첫 정의가 이긴다(XML 규격·roxmltree 실측).
fn scan_entity_decl<'a>(s: &'a str, mut i: usize, entities: &mut HashMap<String, &'a str>) -> usize {
    let b = s.as_bytes();
    let skip_ws = |mut i: usize| {
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        i
    };
    i = skip_ws(i);
    let param = b.get(i) == Some(&b'%')
        && matches!(b.get(i + 1), Some(b' ' | b'\t' | b'\r' | b'\n'));
    if param {
        i = skip_ws(i + 1);
    }
    let name_start = i;
    while i < b.len() && !matches!(b[i], b' ' | b'\t' | b'\r' | b'\n' | b'>') {
        i += 1;
    }
    let name = &s[name_start..i];
    i = skip_ws(i);
    if matches!(b.get(i), Some(b'"' | b'\'')) {
        let q = b[i];
        let v_start = i + 1;
        let mut j = v_start;
        while j < b.len() && b[j] != q {
            j += 1;
        }
        if !name.is_empty() {
            entities.entry(name.to_string()).or_insert(&s[v_start..j.min(b.len())]);
        }
        i = (j + 1).min(b.len());
    }
    // 선언 끝 `>` 까지: 외부 식별자 리터럴의 따옴표는 지킨다.
    let mut quote = 0u8;
    while i < b.len() {
        let c = b[i];
        if quote != 0 {
            if c == quote {
                quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'>' {
            return i + 1;
        }
        i += 1;
    }
    b.len()
}

/// 요소 중첩의 최대 깊이를 센다. 주석·CDATA·처리명령·DOCTYPE·속성값 안의 `<` 는 세지 않는다.
/// 본문에서 참조되는 일반 엔티티는 확장된 마크업의 깊이를 참조 지점 깊이에 합산한다(#15 BLK-1):
/// 엔티티 값 안 중첩은 따옴표 안이라 태그로 세지 않지만, 참조되면 실제 요소가 된다.
/// 미참조 엔티티는 세지 않는다. 엔티티 체인·분기 확장은 명시 스택과 메모이제이션으로
/// 처리해 스캐너 자체가 재귀 깊이나 지수 확장에 무너지지 않는다.
pub(crate) fn nesting_depth(s: &str) -> usize {
    struct Frame<'a> {
        text: &'a str,
        pos: usize,
        /// 엔티티 확장 프레임이면 그 이름(순환 검출·메모이제이션용).
        name: Option<String>,
        entry_depth: isize,
        frame_max: isize,
        /// 순환 참조를 건너뛴 프레임은 메모이제이션하지 않는다(문맥 의존).
        cycle_skip: bool,
        top: bool,
    }
    let mut entities: HashMap<String, &str> = HashMap::new();
    // 엔티티 이름 -> (상대 최대 깊이, 순 깊이 변화)
    let mut cache: HashMap<String, (isize, isize)> = HashMap::new();
    let mut visiting: Vec<String> = Vec::new();
    // 참조 이름 스캔 상한은 선언된 가장 긴 이름에 맞춘다: 고정 상한이면 긴 이름의
    // 참조가 절단돼 확장이 깊이 계산에서 빠진다(#15 qwen 검증).
    let mut max_name_len = 64usize;
    let mut depth: isize = 0;
    let mut max: isize = 0;
    let mut stack: Vec<Frame> = vec![Frame {
        text: s,
        pos: 0,
        name: None,
        entry_depth: 0,
        frame_max: 0,
        cycle_skip: false,
        top: true,
    }];
    while let Some(frame) = stack.last_mut() {
        let text = frame.text;
        let b = text.as_bytes();
        if frame.pos >= b.len() {
            let done = stack.pop().unwrap();
            if done.name.is_some() {
                visiting.pop();
            }
            if let Some(name) = &done.name {
                if !done.cycle_skip {
                    cache.insert(
                        name.clone(),
                        (done.frame_max - done.entry_depth, depth - done.entry_depth),
                    );
                }
            }
            if let Some(parent) = stack.last_mut() {
                parent.frame_max = parent.frame_max.max(done.frame_max);
                parent.cycle_skip |= done.cycle_skip;
            }
            continue;
        }
        // 다음 `<` 또는 `&` 까지 글자 구간은 건너뛴다.
        let start = frame.pos;
        let mut i = start;
        while i < b.len() && b[i] != b'<' && b[i] != b'&' {
            i += 1;
        }
        if i > start {
            frame.pos = i;
            continue;
        }
        if b[i] == b'&' {
            // 엔티티 참조 `&name;` (문자 참조 `&#..;` 와 미리 정의된 엔티티는 요소가 아니다).
            // 이름은 XML Name 이라 한글 등 유니코드 글자를 포함할 수 있다: ASCII 로만
            // 자르면 선언은 모아 놓고 참조를 못 찾아 확장이 깊이에서 빠진다(#15 cue 검증).
            // 선언된 이름과 대조하므로, 이름 후보는 `;` 앞까지 공백·꺾쇠 없이 읽으면 된다.
            let mut j = i + 1;
            while j < b.len() && j - i <= max_name_len + 2 {
                let c = text[j..].chars().next().unwrap();
                if c == ';' || c.is_whitespace() || matches!(c, '<' | '>' | '&' | '"' | '\'') {
                    break;
                }
                j += c.len_utf8();
            }
            if j > i + 1 && b.get(j) == Some(&b';') && b[i + 1] != b'#' {
                let name = &text[i + 1..j];
                frame.pos = j + 1;
                if let Some(&(rel_max, net)) = cache.get(name) {
                    max = max.max(depth + rel_max);
                    frame.frame_max = frame.frame_max.max(depth + rel_max);
                    depth += net;
                } else if visiting.iter().any(|n| n == name) {
                    // 순환 참조는 roxmltree 가 확장하지 않고 글자로 남긴다(#15 실측).
                    frame.cycle_skip = true;
                } else if let Some(&value) = entities.get(name) {
                    visiting.push(name.to_string());
                    let entry = depth;
                    stack.push(Frame {
                        text: value,
                        pos: 0,
                        name: Some(name.to_string()),
                        entry_depth: entry,
                        frame_max: entry,
                        cycle_skip: false,
                        top: false,
                    });
                }
                continue;
            }
            frame.pos = i + 1;
            continue;
        }
        // b[i] == b'<'
        let rest = &text[i..];
        if rest.starts_with("<!--") {
            frame.pos = i + rest[4..].find("-->").map_or(rest.len(), |p| 4 + p + 3);
            continue;
        }
        if rest.starts_with("<![CDATA[") {
            frame.pos = i + rest[9..].find("]]>").map_or(rest.len(), |p| 9 + p + 3);
            continue;
        }
        if rest.starts_with("<?") {
            frame.pos = i + rest[2..].find("?>").map_or(rest.len(), |p| 2 + p + 2);
            continue;
        }
        if frame.top && rest.starts_with("<!DOCTYPE") {
            frame.pos = scan_doctype(text, i, &mut entities);
            max_name_len = entities.keys().map(|k| k.len()).max().unwrap_or(64).max(64);
            // 새 정의가 생겼으므로 이전 메모이제이션은 버린다.
            cache.clear();
            continue;
        }
        if rest.starts_with("<!") {
            // 그 밖의 선언은 roxmltree 가 거부하거나 첫 `>` 에서 끝낸다.
            frame.pos = i + rest.find('>').map_or(rest.len(), |p| p + 1);
            continue;
        }
        // 시작·끝 태그: 따옴표 안의 `>` 는 태그 끝이 아니다
        let mut j = 1usize;
        let mut quote = 0u8;
        let mut self_close = false;
        while j < rest.len() {
            let c = rest.as_bytes()[j];
            if quote != 0 {
                if c == quote {
                    quote = 0;
                }
            } else if c == b'"' || c == b'\'' {
                quote = c;
            } else if c == b'>' {
                self_close = rest.as_bytes()[j - 1] == b'/';
                j += 1;
                break;
            }
            j += 1;
        }
        let closing = rest.as_bytes().get(1) == Some(&b'/');
        if closing {
            depth -= 1;
        } else if !self_close {
            depth += 1;
            max = max.max(depth);
            frame.frame_max = frame.frame_max.max(depth);
        }
        frame.pos = i + j.min(rest.len());
    }
    max.max(0) as usize
}

/// 루트 요소 앞자리의 **실제 DOCTYPE 선언**만 본다(#763).
/// 주석·CDATA·처리명령·속성값 안의 같은 문자열은 세지 않는다. DOCTYPE 은 루트 앞에만 올 수 있으므로
/// 루트 요소가 시작하는 자리에서 멈춘다.
fn has_doctype(s: &str) -> bool {
    let mut i = 0usize;
    while i < s.len() {
        let rest = &s[i..];
        if rest.starts_with("<!--") {
            match rest[4..].find("-->") {
                Some(p) => i += 4 + p + 3,
                None => return false,
            }
            continue;
        }
        if rest.starts_with("<?") {
            match rest[2..].find("?>") {
                Some(p) => i += 2 + p + 2,
                None => return false,
            }
            continue;
        }
        if rest.starts_with("<!") {
            return rest[2..].starts_with("DOCTYPE");
        }
        if rest.starts_with('<') {
            // 루트 요소의 시작 태그: DOCTYPE 은 이미 지나갔다
            return false;
        }
        i += rest.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
    }
    false
}

/// 줄끝 정규화 (XML 1.0 2.11): \r\n 과 홀로 선 \r 을 \n 으로. 문자 참조 &#13; 는 이 뒤에 풀리므로 \r 로 남는다.
pub fn normalize_eol(s: &str) -> Cow<'_, str> {
    let b = s.as_bytes();
    if !b.contains(&b'\r') {
        return Cow::Borrowed(s);
    }
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut rest = b;
    while let Some(i) = rest.iter().position(|&c| c == b'\r') {
        out.extend_from_slice(&rest[..i]);
        out.push(b'\n');
        rest = if rest.get(i + 1) == Some(&b'\n') { &rest[i + 2..] } else { &rest[i + 1..] };
    }
    out.extend_from_slice(rest);
    // \r 은 한 바이트 ASCII 라 UTF-8 경계가 깨지지 않는다
    Cow::Owned(String::from_utf8(out).unwrap())
}

/// 요소 이름 표에 쓰는 FNV-1a (짧은 키라 SipHash 보다 빠르다)
#[derive(Default)]
struct Fnv(u64);
impl std::hash::Hasher for Fnv {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        let mut h = if self.0 == 0 { 0xcbf29ce484222325 } else { self.0 };
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        self.0 = h;
    }
}
