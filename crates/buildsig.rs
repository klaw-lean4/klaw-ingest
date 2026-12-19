//! 경량 Rust 토큰 정규화 해시 생성기 (build.rs 공유 모듈).
//!
//! 주석(`//`, `/* ... */`), 비의미 공백, `#[cfg(test)]` 블록을 제거하고
//! 일반 문자열(`"..."`), 바이트 문자열(`b"..."`), 원시 문자열(`r#"..."#`, `br#"..."#`) 리터럴은
//! 원문 그대로 보존해 플랫폼 독립 결정적 해시를 계산한다 (`INV-06`).

use std::fs;
use std::path::{Path, PathBuf};

#[allow(dead_code)]
pub fn compute_crate_code_sem_hash(manifest_dir: &Path) -> String {
    let src_dir = manifest_dir.join("src");
    let mut files: Vec<PathBuf> = Vec::new();
    collect_rs_files(&src_dir, &mut files);
    files.sort_by(|a, b| {
        let ra = a.strip_prefix(manifest_dir).unwrap_or(a);
        let rb = b.strip_prefix(manifest_dir).unwrap_or(b);
        rel_posix(ra).cmp(&rel_posix(rb))
    });

    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x1000_0000_01b3_1991;
    for path in files {
        println!("cargo:rerun-if-changed={}", path.display());
        let rel = path.strip_prefix(manifest_dir).unwrap_or(&path);
        let rel_s = rel_posix(rel);
        let src = fs::read_to_string(&path).unwrap_or_default();
        let norm = normalize_rust_tokens(&src);
        feed(&mut h1, &mut h2, rel_s.as_bytes());
        feed(&mut h1, &mut h2, &[0u8]);
        feed(&mut h1, &mut h2, norm.as_bytes());
        feed(&mut h1, &mut h2, &[0xffu8]);
    }
    let cargo_toml = manifest_dir.join("Cargo.toml");
    if cargo_toml.exists() {
        println!("cargo:rerun-if-changed={}", cargo_toml.display());
    }
    format!("KLW_CODE_{h1:016x}{h2:016x}")
}

#[allow(dead_code)]
pub fn hash_normalized_str(src: &str) -> String {
    let norm = normalize_rust_tokens(src);
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x1000_0000_01b3_1991;
    feed(&mut h1, &mut h2, norm.as_bytes());
    format!("KLW_CODE_{h1:016x}{h2:016x}")
}

fn feed(h1: &mut u64, h2: &mut u64, data: &[u8]) {
    for &b in data {
        *h1 ^= u64::from(b);
        *h1 = h1.wrapping_mul(0x0100_0000_01b3);
        *h2 ^= u64::from(b).rotate_left(17);
        *h2 = h2.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() {
            collect_rs_files(&p, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(p);
        }
    }
}

fn rel_posix(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// 주석·비의미 공백·`#[cfg(test)]` 아이템을 제거하고 문자열·원시 문자열 리터럴을 보존한다.
pub fn normalize_rust_tokens(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0usize;
    let mut prev_ws = false;

    while i < bytes.len() {
        // #[cfg(test)] 블록 제거 (뒤따르는 mod/fn 블록 또는 세미콜론 아이템 건너뜀)
        if bytes[i] == b'#' {
            if let Some(next_i) = skip_cfg_test_item(bytes, i) {
                i = next_i;
                prev_ws = true;
                continue;
            }
        }

        // 줄 주석 //
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            prev_ws = true;
            continue;
        }

        // 중첩 블록 주석 /* ... */
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut depth = 1i32;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            prev_ws = true;
            continue;
        }

        // 원시 문자열: r"...", r#"..."#, br#"..."#, cr#"..."#
        if let Some((start, end)) = match_raw_string(bytes, i) {
            if prev_ws && last_is_ident(&out) {
                out.push(' ');
            }
            out.push_str(&src[start..end]);
            i = end;
            prev_ws = false;
            continue;
        }

        // 일반 문자열 / 바이트 문자열: "...", b"..."
        if bytes[i] == b'"'
            || (bytes[i] == b'b' && i + 1 < bytes.len() && bytes[i + 1] == b'"')
        {
            let start = i;
            if bytes[i] == b'b' {
                if prev_ws && last_is_ident(&out) {
                    out.push(' ');
                }
                i += 1;
            }
            i += 1;
            let mut esc = false;
            while i < bytes.len() {
                let b = bytes[i];
                if esc {
                    esc = false;
                } else if b == b'\\' {
                    esc = true;
                } else if b == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(&src[start..i]);
            prev_ws = false;
            continue;
        }

        // 문자 리터럴 (라이프타임 'a 와 구분: 닫는 ' 가 가까이 있는 경우만)
        if bytes[i] == b'\'' {
            if let Some(end) = match_char_literal(bytes, i) {
                out.push_str(&src[i..end]);
                i = end;
                prev_ws = false;
                continue;
            }
        }

        let ch = src[i..].chars().next().unwrap();
        if ch.is_whitespace() {
            prev_ws = true;
        } else {
            if prev_ws && last_is_ident(&out) && is_ident(ch) {
                out.push(' ');
            }
            out.push(ch);
            prev_ws = false;
        }
        i += ch.len_utf8();
    }
    out
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn last_is_ident(out: &str) -> bool {
    out.chars().last().is_some_and(is_ident)
}

fn match_raw_string(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    let mut j = i;
    if bytes[j] == b'b' || bytes[j] == b'c' {
        j += 1;
        if j >= bytes.len() {
            return None;
        }
    }
    if bytes[j] != b'r' {
        return None;
    }
    // 이전 문자가 식별자면 raw string 이 아님 (예: str"")
    if i > 0 {
        let prev = bytes[i - 1];
        if prev.is_ascii_alphanumeric() || prev == b'_' {
            return None;
        }
    }
    j += 1;
    let mut hashes = 0usize;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b'"' {
        return None;
    }
    j += 1;
    while j < bytes.len() {
        if bytes[j] == b'"' {
            let mut ok = true;
            for k in 0..hashes {
                if j + 1 + k >= bytes.len() || bytes[j + 1 + k] != b'#' {
                    ok = false;
                    break;
                }
            }
            if ok {
                return Some((i, j + 1 + hashes));
            }
        }
        j += 1;
    }
    Some((i, bytes.len()))
}

fn match_char_literal(bytes: &[u8], i: usize) -> Option<usize> {
    if i + 2 >= bytes.len() {
        return None;
    }
    if bytes[i + 1] == b'\\' {
        let mut j = i + 2;
        while j < bytes.len() && j <= i + 12 {
            if bytes[j] == b'\'' {
                return Some(j + 1);
            }
            if bytes[j] == b'\n' {
                return None;
            }
            j += 1;
        }
        None
    } else {
        // UTF-8 한 글자 뒤가 ' 인 경우
        let ch = std::str::from_utf8(&bytes[i + 1..]).ok()?.chars().next()?;
        let after = i + 1 + ch.len_utf8();
        if after < bytes.len() && bytes[after] == b'\'' {
            Some(after + 1)
        } else {
            None
        }
    }
}

fn skip_cfg_test_item(bytes: &[u8], start: usize) -> Option<usize> {
    let rest = &bytes[start..];
    if !rest.starts_with(b"#[") {
        return None;
    }
    let mut j = start + 2;
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    let attr = b"cfg(test)";
    if bytes.len().saturating_sub(j) < attr.len() {
        return None;
    }
    // cfg(test) 공백 허용 매칭
    let close_bracket = find_matching_bracket(bytes, start + 1)?;
    let inner = std::str::from_utf8(&bytes[start + 2..close_bracket]).ok()?;
    let compact: String = inner.chars().filter(|c| !c.is_whitespace()).collect();
    if compact != "cfg(test)" {
        return None;
    }
    j = close_bracket + 1;
    // 추가 속성(#[allow(...)]) 및 주석·공백 건너뛰기
    loop {
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j + 1 < bytes.len() && bytes[j] == b'/' && bytes[j + 1] == b'/' {
            j += 2;
            while j < bytes.len() && bytes[j] != b'\n' {
                j += 1;
            }
            continue;
        }
        if j + 1 < bytes.len() && bytes[j] == b'/' && bytes[j + 1] == b'*' {
            j += 2;
            let mut d = 1i32;
            while j < bytes.len() && d > 0 {
                if j + 1 < bytes.len() && bytes[j] == b'/' && bytes[j + 1] == b'*' {
                    d += 1;
                    j += 2;
                } else if j + 1 < bytes.len() && bytes[j] == b'*' && bytes[j + 1] == b'/' {
                    d -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            continue;
        }
        if j + 1 < bytes.len() && bytes[j] == b'#' && bytes[j + 1] == b'[' {
            let cb = find_matching_bracket(bytes, j + 1)?;
            j = cb + 1;
            continue;
        }
        break;
    }
    // 아이템 본문({ ... } 또는 ;)까지 건너뛴다 (문자열·주석 인식)
    while j < bytes.len() {
        let b = bytes[j];
        if b == b';' {
            return Some(j + 1);
        }
        if b == b'{' {
            return Some(skip_balanced_braces(bytes, j));
        }
        if b == b'/' && j + 1 < bytes.len() && bytes[j + 1] == b'/' {
            j += 2;
            while j < bytes.len() && bytes[j] != b'\n' {
                j += 1;
            }
            continue;
        }
        j += 1;
    }
    Some(bytes.len())
}

fn find_matching_bracket(bytes: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut j = open;
    while j < bytes.len() {
        match bytes[j] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
        j += 1;
    }
    None
}

fn skip_balanced_braces(bytes: &[u8], open: usize) -> usize {
    let mut depth = 0i32;
    let mut j = open;
    while j < bytes.len() {
        if bytes[j] == b'/' && j + 1 < bytes.len() && bytes[j + 1] == b'/' {
            j += 2;
            while j < bytes.len() && bytes[j] != b'\n' {
                j += 1;
            }
            continue;
        }
        if bytes[j] == b'/' && j + 1 < bytes.len() && bytes[j + 1] == b'*' {
            j += 2;
            let mut d = 1i32;
            while j < bytes.len() && d > 0 {
                if j + 1 < bytes.len() && bytes[j] == b'/' && bytes[j + 1] == b'*' {
                    d += 1;
                    j += 2;
                } else if j + 1 < bytes.len() && bytes[j] == b'*' && bytes[j + 1] == b'/' {
                    d -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            continue;
        }
        if let Some((_, end)) = match_raw_string(bytes, j) {
            j = end;
            continue;
        }
        if bytes[j] == b'"' {
            j += 1;
            let mut esc = false;
            while j < bytes.len() {
                if esc {
                    esc = false;
                } else if bytes[j] == b'\\' {
                    esc = true;
                } else if bytes[j] == b'"' {
                    j += 1;
                    break;
                }
                j += 1;
            }
            continue;
        }
        if bytes[j] == b'\'' {
            if let Some(end) = match_char_literal(bytes, j) {
                j = end;
                continue;
            }
        }
        match bytes[j] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return j + 1;
                }
            }
            _ => {}
        }
        j += 1;
    }
    bytes.len()
}
