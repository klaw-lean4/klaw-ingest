//! `ksem/source_audit.py` 의 Rust 구현 (#180, #366, klaw-ingest#10, #13).
//!
//! `klaw-audit --snap DIR --out DIR [--jobs N] [--semantic-scope S]...` 는
//! Python 없이 Rust 스캐너만으로 `source_audit.json` 을 생성한다.
//!
//! `klaw-audit scan FILE...` 은 빠른 스캐너 + 폴백 검증 결과를 파일별 JSONL 로 내며
//! 유효하지 않은 XML·읽기 실패 시 종료 코드 1(내부 엔진 오류 시 2)을 돌려준다.

mod json;
mod scan;
mod snap_manifest;

use json::J;
use klaw_xml::body_file_name;
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

/// 파일 하나의 결과: 파이썬 `_scan_xml` 의 (root_tag, elements, text_characters, error).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FileRes {
    root: String,
    elements: u64,
    chars: u64,
    error: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BomKind {
    None,
    Utf8,
    Utf16Be,
    Utf16Le,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeclEnc {
    Default,
    Utf8,
    UsAscii,
    Latin1,
    Utf16,
}

fn is_xml_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

fn is_xml_name_start_no_colon(c: char) -> bool {
    let u = c as u32;
    c.is_ascii_alphabetic()
        || c == '_'
        || matches!(
            u,
            0xC0..=0xD6
                | 0xD8..=0xF6
                | 0xF8..=0x2FF
                | 0x370..=0x37D
                | 0x37F..=0x1FFF
                | 0x200C..=0x200D
                | 0x2070..=0x218F
                | 0x2C00..=0x2FEF
                | 0x3001..=0xD7FF
                | 0xF900..=0xFDCF
                | 0xFDF0..=0xFFFD
                | 0x10000..=0xEFFFF
        )
}

fn is_xml_name_char_no_colon(c: char) -> bool {
    let u = c as u32;
    is_xml_name_start_no_colon(c)
        || c.is_ascii_digit()
        || c == '-'
        || c == '.'
        || u == 0xB7
        || (0x0300..=0x036F).contains(&u)
        || (0x203F..=0x2040).contains(&u)
}

fn is_valid_ncname(s: &str) -> bool {
    let mut it = s.chars();
    let Some(first) = it.next() else {
        return false;
    };
    is_xml_name_start_no_colon(first) && it.all(is_xml_name_char_no_colon)
}

fn is_valid_qname(s: &str) -> bool {
    match s.split_once(':') {
        None => is_valid_ncname(s),
        Some((pfx, local)) => {
            !local.contains(':') && is_valid_ncname(pfx) && is_valid_ncname(local)
        }
    }
}

fn is_valid_enc_name(s: &str) -> bool {
    let mut it = s.bytes();
    let Some(first) = it.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && it.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn unescape_ns_uri(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        if let Some(semi) = rest.find(';') {
            let ent = &rest[..semi];
            rest = &rest[semi + 1..];
            match ent {
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "amp" => out.push('&'),
                "apos" => out.push('\''),
                "quot" => out.push('"'),
                _ if ent.starts_with("#x") => {
                    if let Ok(v) = u32::from_str_radix(&ent[2..], 16) {
                        if let Some(c) = char::from_u32(v) {
                            out.push(c);
                        }
                    }
                }
                _ if ent.starts_with('#') => {
                    if let Ok(v) = ent[1..].parse::<u32>() {
                        if let Some(c) = char::from_u32(v) {
                            out.push(c);
                        }
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(ent);
                    out.push(';');
                }
            }
        } else {
            out.push('&');
            break;
        }
    }
    out.push_str(rest);
    out
}

fn validate_xml_decl_and_encoding(text: &str, bom: BomKind) -> Result<(usize, DeclEnc), String> {
    if !text.starts_with("<?") {
        return Ok((0, DeclEnc::Default));
    }
    let after_q = &text[2..];
    let name_len = after_q
        .find(|c: char| !is_xml_name_char_no_colon(c) && c != ':')
        .unwrap_or(after_q.len());
    if name_len == 0 {
        return Err("empty PI target".into());
    }
    let target = &after_q[..name_len];
    if !target.eq_ignore_ascii_case("xml") {
        return Ok((0, DeclEnc::Default));
    }
    if target != "xml" {
        return Err(format!("invalid XML declaration target `{target}`"));
    }
    let bytes = text.as_bytes();
    let mut i = 5usize;
    let skip_ws = |idx: &mut usize| -> usize {
        let st = *idx;
        while *idx < bytes.len() && matches!(bytes[*idx], b' ' | b'\t' | b'\r' | b'\n') {
            *idx += 1;
        }
        *idx - st
    };
    if skip_ws(&mut i) == 0 {
        return Err("missing whitespace after <?xml".into());
    }
    let read_eq_quoted = |idx: &mut usize| -> Result<&str, String> {
        skip_ws(idx);
        if bytes.get(*idx) != Some(&b'=') {
            return Err("expected `=` in XML declaration".into());
        }
        *idx += 1;
        skip_ws(idx);
        let q = *bytes
            .get(*idx)
            .ok_or_else(|| "unclosed XML declaration".to_string())?;
        if q != b'"' && q != b'\'' {
            return Err("expected quote in XML declaration".into());
        }
        *idx += 1;
        let st = *idx;
        while *idx < bytes.len() && bytes[*idx] != q {
            *idx += 1;
        }
        if *idx >= bytes.len() {
            return Err("unclosed quote in XML declaration".into());
        }
        let val = &text[st..*idx];
        *idx += 1;
        Ok(val)
    };
    if !bytes[i..].starts_with(b"version") {
        return Err("missing version in XML declaration".into());
    }
    i += 7;
    let ver = read_eq_quoted(&mut i)?;
    if ver != "1.0" && ver != "1.1" {
        return Err(format!("invalid XML version `{ver}`"));
    }
    let mut seen_enc = false;
    let mut seen_sa = false;
    let mut decl_enc = DeclEnc::Default;
    loop {
        let had_ws = skip_ws(&mut i) > 0;
        if bytes[i..].starts_with(b"?>") {
            i += 2;
            break;
        }
        if !had_ws {
            return Err("missing whitespace between XML declaration attributes".into());
        }
        if !seen_enc && !seen_sa && bytes[i..].starts_with(b"encoding") {
            i += 8;
            let enc = read_eq_quoted(&mut i)?;
            if !is_valid_enc_name(enc) {
                return Err(format!("invalid encoding name `{enc}`"));
            }
            // 임의 하이픈·밑줄 제거(`u-t-f-8`, `utf_16` 등) 대신 아래 명시 허용 집합만 정확히 대조한다 (#10).
            // 정책: utf-8/utf8/utf_8, us-ascii/ascii, iso-8859-1/latin1/latin-1/iso_8859_1,
            // utf-16/utf16(BOM 필수), BOM 일치 utf-16be/utf-16le 만 허용한다.
            let enc_lc = enc.to_ascii_lowercase();
            let parsed_enc = match enc_lc.as_str() {
                "utf-8" | "utf8" | "utf_8" => DeclEnc::Utf8,
                "us-ascii" | "ascii" => DeclEnc::UsAscii,
                "iso-8859-1" | "latin1" | "latin-1" | "iso_8859_1" => DeclEnc::Latin1,
                "utf-16" | "utf16" => DeclEnc::Utf16,
                "utf-16be" if bom == BomKind::Utf16Be => DeclEnc::Utf16,
                "utf-16le" if bom == BomKind::Utf16Le => DeclEnc::Utf16,
                _ => return Err(format!("encoding mismatch for `{enc}`")),
            };
            let ok_enc = match bom {
                BomKind::Utf16Be | BomKind::Utf16Le => parsed_enc == DeclEnc::Utf16,
                BomKind::Utf8 => parsed_enc == DeclEnc::Utf8,
                BomKind::None => matches!(
                    parsed_enc,
                    DeclEnc::Utf8 | DeclEnc::UsAscii | DeclEnc::Latin1
                ),
            };
            if !ok_enc {
                return Err(format!("encoding mismatch for `{enc}`"));
            }
            decl_enc = parsed_enc;
            seen_enc = true;
        } else if !seen_sa && bytes[i..].starts_with(b"standalone") {
            i += 10;
            let sa = read_eq_quoted(&mut i)?;
            if sa != "yes" && sa != "no" {
                return Err(format!("invalid standalone value `{sa}`"));
            }
            seen_sa = true;
        } else {
            return Err("unexpected attribute in XML declaration".into());
        }
    }
    Ok((i, decl_enc))
}

fn validate_strict_xml_tokens(text: &str, start_offset: usize) -> Result<(), String> {
    let b = text.as_bytes();
    let mut i = start_offset;
    let mut seen_attrs = scan::AttrSet::new();
    while i < b.len() {
        let Some(rel_lt) = memchr::memchr(b'<', &b[i..]) else {
            break;
        };
        i += rel_lt;
        if b[i..].starts_with(b"<!--") {
            i += 4;
            let Some(end) = memchr::memmem::find(&b[i..], b"-->") else {
                return Err("unclosed comment".into());
            };
            if memchr::memmem::find(&b[i..i + end], b"--").is_some() {
                return Err("`--` inside comment".into());
            }
            i += end + 3;
            continue;
        }
        if b[i..].starts_with(b"<![CDATA[") {
            i += 9;
            let Some(end) = memchr::memmem::find(&b[i..], b"]]>") else {
                return Err("unclosed CDATA".into());
            };
            i += end + 3;
            continue;
        }
        if b[i..].starts_with(b"<?") {
            i += 2;
            let st = i;
            while i < b.len() {
                let ch = text[i..].chars().next().unwrap();
                if is_xml_ws(ch) || b[i..].starts_with(b"?>") {
                    break;
                }
                i += ch.len_utf8();
            }
            let target = &text[st..i];
            if !is_valid_ncname(target) || target.eq_ignore_ascii_case("xml") {
                return Err(format!("invalid PI target `{target}`"));
            }
            let Some(end) = memchr::memmem::find(&b[i..], b"?>") else {
                return Err("unclosed PI".into());
            };
            i += end + 2;
            continue;
        }
        if b[i..].starts_with(b"<!DOCTYPE") {
            i += 9;
            let mut bracket_depth = 0usize;
            while i < b.len() {
                if b[i..].starts_with(b"<!--") {
                    i += 4;
                    let Some(end) = memchr::memmem::find(&b[i..], b"-->") else {
                        return Err("unclosed comment in DOCTYPE".into());
                    };
                    i += end + 3;
                    continue;
                }
                if b[i..].starts_with(b"<?") {
                    i += 2;
                    let st = i;
                    while i < b.len() {
                        let ch = text[i..].chars().next().unwrap();
                        if is_xml_ws(ch) || b[i..].starts_with(b"?>") {
                            break;
                        }
                        i += ch.len_utf8();
                    }
                    let target = &text[st..i];
                    if !is_valid_ncname(target) || target.eq_ignore_ascii_case("xml") {
                        return Err(format!("invalid PI target `{target}` in DOCTYPE"));
                    }
                    let Some(end) = memchr::memmem::find(&b[i..], b"?>") else {
                        return Err("unclosed PI in DOCTYPE".into());
                    };
                    i += end + 2;
                    continue;
                }
                match b[i] {
                    b'"' | b'\'' => {
                        let q = b[i];
                        i += 1;
                        while i < b.len() && b[i] != q {
                            i += 1;
                        }
                        if i >= b.len() {
                            return Err("unclosed quote in DOCTYPE".into());
                        }
                        i += 1;
                    }
                    b'[' => {
                        bracket_depth += 1;
                        i += 1;
                    }
                    b']' => {
                        bracket_depth = bracket_depth.saturating_sub(1);
                        i += 1;
                    }
                    b'>' if bracket_depth == 0 => {
                        i += 1;
                        break;
                    }
                    _ => {
                        let ch = text[i..].chars().next().unwrap();
                        i += ch.len_utf8();
                    }
                }
            }
            continue;
        }
        if b[i..].starts_with(b"<!") {
            return Err("unsupported markup declaration".into());
        }
        if b[i..].starts_with(b"</") {
            i += 2;
            let st = i;
            while i < b.len() {
                let ch = text[i..].chars().next().unwrap();
                if ch == '\u{FEFF}' {
                    return Err("U+FEFF inside end tag".into());
                }
                if is_xml_ws(ch) || ch == '>' {
                    break;
                }
                i += ch.len_utf8();
            }
            let el_name = &text[st..i];
            if !is_valid_qname(el_name) {
                return Err(format!("invalid end-tag QName `{el_name}`"));
            }
            while i < b.len() {
                let ch = text[i..].chars().next().unwrap();
                if ch == '\u{FEFF}' {
                    return Err("U+FEFF inside end tag".into());
                }
                if !is_xml_ws(ch) {
                    break;
                }
                i += ch.len_utf8();
            }
            if b.get(i) != Some(&b'>') {
                return Err("malformed end tag".into());
            }
            i += 1;
            continue;
        }
        // Start tag: `<QName ...>` or `<QName .../>`
        i += 1;
        let st = i;
        while i < b.len() {
            let ch = text[i..].chars().next().unwrap();
            if ch == '\u{FEFF}' {
                return Err("U+FEFF inside start tag".into());
            }
            if is_xml_ws(ch) || ch == '>' || ch == '/' {
                break;
            }
            i += ch.len_utf8();
        }
        let el_name = &text[st..i];
        if !is_valid_qname(el_name) {
            return Err(format!("invalid element QName `{el_name}`"));
        }
        seen_attrs.clear();
        loop {
            let mut had_ws = false;
            while i < b.len() {
                let ch = text[i..].chars().next().unwrap();
                if ch == '\u{FEFF}' {
                    return Err("U+FEFF inside start tag".into());
                }
                if !is_xml_ws(ch) {
                    break;
                }
                had_ws = true;
                i += ch.len_utf8();
            }
            if i >= b.len() {
                return Err("unclosed start tag".into());
            }
            if b[i] == b'>' {
                i += 1;
                break;
            }
            if b[i] == b'/' {
                i += 1;
                if b.get(i) != Some(&b'>') {
                    return Err("malformed empty-element tag".into());
                }
                i += 1;
                break;
            }
            if !had_ws {
                return Err("missing whitespace before attribute".into());
            }
            let ast = i;
            while i < b.len() {
                let ch = text[i..].chars().next().unwrap();
                if ch == '\u{FEFF}' {
                    return Err("U+FEFF inside attribute name".into());
                }
                if is_xml_ws(ch) || matches!(ch, '=' | '>' | '/' | '"' | '\'') {
                    break;
                }
                i += ch.len_utf8();
            }
            let attr_name = &text[ast..i];
            if !is_valid_qname(attr_name) {
                return Err(format!("invalid attribute QName `{attr_name}`"));
            }
            if !seen_attrs.insert(attr_name) {
                return Err(format!("duplicate attribute `{attr_name}`"));
            }
            while i < b.len() {
                let ch = text[i..].chars().next().unwrap();
                if ch == '\u{FEFF}' {
                    return Err("U+FEFF inside start tag".into());
                }
                if !is_xml_ws(ch) {
                    break;
                }
                i += ch.len_utf8();
            }
            if b.get(i) != Some(&b'=') {
                return Err("expected `=` after attribute name".into());
            }
            i += 1;
            while i < b.len() {
                let ch = text[i..].chars().next().unwrap();
                if ch == '\u{FEFF}' {
                    return Err("U+FEFF inside start tag".into());
                }
                if !is_xml_ws(ch) {
                    break;
                }
                i += ch.len_utf8();
            }
            let Some(&q) = b.get(i) else {
                return Err("unclosed attribute".into());
            };
            if q != b'"' && q != b'\'' {
                return Err("expected quote for attribute value".into());
            }
            i += 1;
            let vst = i;
            while i < b.len() && b[i] != q {
                if b[i] == b'<' {
                    return Err("`<` inside attribute value".into());
                }
                i += 1;
            }
            if i >= b.len() {
                return Err("unclosed attribute value".into());
            }
            let raw_val = &text[vst..i];
            i += 1;
            if attr_name == "xmlns" {
                let uri = unescape_ns_uri(raw_val);
                if uri == "http://www.w3.org/2000/xmlns/"
                    || uri == "http://www.w3.org/XML/1998/namespace"
                {
                    return Err(format!("reserved default namespace URI `{uri}`"));
                }
            } else if let Some(prefix) = attr_name.strip_prefix("xmlns:") {
                let uri = unescape_ns_uri(raw_val);
                if prefix == "xmlns" {
                    return Err("illegal `xmlns:xmlns` declaration".into());
                }
                if uri.is_empty() {
                    return Err(format!(
                        "prefix undeclaring `xmlns:{prefix}=\"\"` forbidden in XML 1.0"
                    ));
                }
                if uri == "http://www.w3.org/2000/xmlns/" {
                    return Err("reserved xmlns namespace URI".into());
                }
                if (prefix == "xml") != (uri == "http://www.w3.org/XML/1998/namespace") {
                    return Err(format!("invalid xml namespace binding for `{prefix}`"));
                }
            }
        }
    }
    Ok(())
}

fn decode_xml_text(data: &[u8]) -> Result<(std::borrow::Cow<'_, str>, usize), String> {
    if data.is_empty() {
        return Err("empty input".into());
    }
    if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
        let body = &data[3..];
        let s = std::str::from_utf8(body).map_err(|e| format!("utf8: {e}"))?;
        if s.starts_with('\u{FEFF}')
            || body.starts_with(&[0xFE, 0xFF])
            || body.starts_with(&[0xFF, 0xFE])
        {
            return Err("double BOM".into());
        }
        let (decl_end, _) = validate_xml_decl_and_encoding(s, BomKind::Utf8)?;
        validate_strict_xml_tokens(s, decl_end)?;
        return Ok((std::borrow::Cow::Borrowed(s), decl_end));
    }
    if let Some((be, out)) = scan::decode_utf16(data) {
        // BOM 있는 UTF-16과, 선언·첫 코드 단위 패턴으로 식별되는 BOM 없는 UTF-16.
        let bom = if be {
            BomKind::Utf16Be
        } else {
            BomKind::Utf16Le
        };
        let (decl_end, _) = validate_xml_decl_and_encoding(&out, bom)?;
        validate_strict_xml_tokens(&out, decl_end)?;
        return Ok((std::borrow::Cow::Owned(out), decl_end));
    }
    if data.len() >= 2 && (data[0] == 0 || data[1] == 0) {
        return Err("utf16: odd byte length, unpaired surrogate, or double BOM".into());
    }
    if data.starts_with(b"<?") {
        if let Some(q_end) = memchr::memmem::find(data, b"?>") {
            let head = std::str::from_utf8(&data[..q_end + 2])
                .map_err(|e| format!("xml declaration utf8: {e}"))?;
            let (decl_end, decl_enc) = validate_xml_decl_and_encoding(head, BomKind::None)?;
            if decl_end > 0 {
                return match decl_enc {
                    DeclEnc::UsAscii => {
                        if !data.is_ascii() {
                            return Err("non-ASCII byte in US-ASCII document".into());
                        }
                        let s = std::str::from_utf8(data).map_err(|e| format!("utf8: {e}"))?;
                        validate_strict_xml_tokens(s, decl_end)?;
                        Ok((std::borrow::Cow::Borrowed(s), decl_end))
                    }
                    DeclEnc::Latin1 => {
                        let owned: String = data.iter().map(|&b| b as char).collect();
                        let (owned_decl_end, _) =
                            validate_xml_decl_and_encoding(&owned, BomKind::None)?;
                        validate_strict_xml_tokens(&owned, owned_decl_end)?;
                        Ok((std::borrow::Cow::Owned(owned), owned_decl_end))
                    }
                    _ => {
                        let s = std::str::from_utf8(data).map_err(|e| format!("utf8: {e}"))?;
                        validate_strict_xml_tokens(s, decl_end)?;
                        Ok((std::borrow::Cow::Borrowed(s), decl_end))
                    }
                };
            }
        }
    }
    let s = std::str::from_utf8(data).map_err(|e| format!("utf8: {e}"))?;
    let (decl_end, _) = validate_xml_decl_and_encoding(s, BomKind::None)?;
    validate_strict_xml_tokens(s, decl_end)?;
    Ok((std::borrow::Cow::Borrowed(s), decl_end))
}

#[inline]
fn is_xml_char_u32(c: u32) -> bool {
    matches!(c, 0x9 | 0xA | 0xD | 0x20..=0xD7FF | 0xE000..=0xFFFD | 0x10000..=0x10FFFF)
}

fn decode_xml_ref(raw: &str) -> Result<char, String> {
    match raw {
        "lt" => Ok('<'),
        "gt" => Ok('>'),
        "amp" => Ok('&'),
        "apos" => Ok('\''),
        "quot" => Ok('"'),
        _ if raw.starts_with("#x") => {
            let hex = &raw[2..];
            if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("invalid hex char ref `&#x{hex};`"));
            }
            let mut v = 0u32;
            for &d in hex.as_bytes() {
                v = v
                    .saturating_mul(16)
                    .saturating_add((d as char).to_digit(16).unwrap());
            }
            if !is_xml_char_u32(v) {
                return Err(format!("non-XML char ref `&#x{hex};`"));
            }
            char::from_u32(v).ok_or_else(|| format!("invalid scalar `&#x{hex};`"))
        }
        _ if raw.starts_with('#') => {
            let dec = &raw[1..];
            if dec.is_empty() || !dec.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("invalid decimal char ref `&#{dec};`"));
            }
            let mut v = 0u32;
            for &d in dec.as_bytes() {
                v = v
                    .saturating_mul(10)
                    .saturating_add((d as char).to_digit(10).unwrap());
            }
            if !is_xml_char_u32(v) {
                return Err(format!("non-XML char ref `&#{dec};`"));
            }
            char::from_u32(v).ok_or_else(|| format!("invalid scalar `&#{dec};`"))
        }
        _ => Err(format!("undefined entity `&{raw};`")),
    }
}

fn unescape_attr_value(raw: &str) -> Result<String, String> {
    if !raw.contains('&') && !raw.bytes().any(|b| matches!(b, b'\t' | b'\r' | b'\n')) {
        return Ok(raw.to_string());
    }
    let b = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'\r' => {
                if b.get(i + 1) == Some(&b'\n') {
                    i += 2;
                } else {
                    i += 1;
                }
                out.push(' ');
            }
            b'\n' | b'\t' => {
                out.push(' ');
                i += 1;
            }
            b'&' => {
                let Some(semi) = memchr::memchr(b';', &b[i + 1..]) else {
                    return Err("unterminated reference in attribute value".into());
                };
                let ch = decode_xml_ref(&raw[i + 1..i + 1 + semi])?;
                out.push(ch);
                i += semi + 2;
            }
            _ => {
                let ch = raw[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    Ok(out)
}

fn has_doctype_decl(text: &str, decl_end: usize) -> bool {
    let b = text.as_bytes();
    let mut i = decl_end;
    while i < b.len() {
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if b[i..].starts_with(b"<!--") {
            let Some(end) = memchr::memmem::find(&b[i + 4..], b"-->") else {
                return false;
            };
            i += 4 + end + 3;
        } else if b[i..].starts_with(b"<?") {
            let Some(end) = memchr::memmem::find(&b[i + 2..], b"?>") else {
                return false;
            };
            i += 2 + end + 2;
        } else {
            return b[i..].starts_with(b"<!DOCTYPE");
        }
    }
    false
}

/// 실제 최대 요소 중첩 깊이와 `xmlns` 토큰 등장 수를 한 번에 센다.
/// 형제 요소만 많은 평탄한 문서에서 불필요한 대용량 스택 스레드를 띄우지 않기 위함이다.
fn measure_nesting_and_xmlns(text: &str, decl_end: usize) -> (usize, usize) {
    let b = text.as_bytes();
    let mut i = decl_end;
    let mut depth = 0usize;
    let mut max_depth = 0usize;
    let xmlns_hits = memchr::memmem::find_iter(&b[decl_end..], b"xmlns").count();
    while i < b.len() {
        let Some(rel) = memchr::memchr(b'<', &b[i..]) else {
            break;
        };
        i += rel;
        if b[i..].starts_with(b"<!--") {
            let Some(end) = memchr::memmem::find(&b[i + 4..], b"-->") else {
                break;
            };
            i += 4 + end + 3;
        } else if b[i..].starts_with(b"<![CDATA[") {
            let Some(end) = memchr::memmem::find(&b[i + 9..], b"]]>") else {
                break;
            };
            i += 9 + end + 3;
        } else if b[i..].starts_with(b"<?") {
            let Some(end) = memchr::memmem::find(&b[i + 2..], b"?>") else {
                break;
            };
            i += 2 + end + 2;
        } else if b[i..].starts_with(b"<!DOCTYPE") {
            i += 9;
            let mut br = 0usize;
            while i < b.len() {
                match b[i] {
                    b'"' | b'\'' => {
                        let q = b[i];
                        i += 1;
                        while i < b.len() && b[i] != q {
                            i += 1;
                        }
                        i += 1;
                    }
                    b'[' => {
                        br += 1;
                        i += 1;
                    }
                    b']' => {
                        br = br.saturating_sub(1);
                        i += 1;
                    }
                    b'>' if br == 0 => {
                        i += 1;
                        break;
                    }
                    _ => i += 1,
                }
            }
        } else if b[i..].starts_with(b"</") {
            depth = depth.saturating_sub(1);
            let Some(end) = memchr::memchr(b'>', &b[i + 2..]) else {
                break;
            };
            i += 2 + end + 1;
        } else {
            i += 1;
            let mut empty = false;
            while i < b.len() {
                match b[i] {
                    b'"' | b'\'' => {
                        let q = b[i];
                        i += 1;
                        while i < b.len() && b[i] != q {
                            i += 1;
                        }
                        i += 1;
                    }
                    b'/' if b.get(i + 1) == Some(&b'>') => {
                        empty = true;
                        i += 2;
                        break;
                    }
                    b'>' => {
                        i += 1;
                        break;
                    }
                    _ => i += 1,
                }
            }
            if empty {
                max_depth = max_depth.max(depth + 1);
            } else {
                depth += 1;
                max_depth = max_depth.max(depth);
            }
        }
    }
    (max_depth, xmlns_hits)
}

/// DOCTYPE이 없는 XML 1.0 + Namespaces 1.0 문서를 호출 스택 재귀 없이 힙 스택과
/// undo 로그만으로 검증·집계한다 (#13).
/// 깊게 중첩되거나 이름공간 선언이 2^16개를 넘는 문서에서도 `roxmltree` 재귀 스택·
/// `ShortRange`/`NamespaceIdx` 한계 패닉 없이 선형 시간에 동일한 `(root, elements, chars)`를 낸다.
fn parse_iterative_no_dtd<'a>(text: &'a str, decl_end: usize) -> Result<(String, u64, u64), String> {
    enum NsUndo<'a> {
        Default(String),
        Prefix(&'a str, Option<String>),
    }

    if let Some(bad) = text.chars().find(|&c| !is_xml_char_u32(c as u32)) {
        return Err(format!("non-XML character U+{:04X}", bad as u32));
    }

    let b = text.as_bytes();
    let mut i = decl_end;
    while i < b.len() {
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if i >= b.len() {
            return Err("no root element".into());
        }
        if b[i..].starts_with(b"<!--") {
            let end = memchr::memmem::find(&b[i + 4..], b"-->").ok_or("unclosed comment")?;
            i += 4 + end + 3;
        } else if b[i..].starts_with(b"<?") {
            let end = memchr::memmem::find(&b[i + 2..], b"?>").ok_or("unclosed PI")?;
            i += 2 + end + 2;
        } else if b[i] == b'<' && !matches!(b.get(i + 1), Some(b'!') | Some(b'?') | Some(b'/')) {
            break;
        } else {
            return Err("unexpected content before root element".into());
        }
    }
    if i >= b.len() {
        return Err("no root element".into());
    }

    let mut default_ns = String::new();
    let mut prefix_map: HashMap<&'a str, String> = HashMap::new();
    prefix_map.insert("xml", "http://www.w3.org/XML/1998/namespace".to_string());
    let mut undo_log: Vec<NsUndo<'a>> = Vec::new();
    let mut elem_stack: Vec<(&'a str, usize)> = Vec::new();
    let mut prefixed_attrs: Vec<(&'a str, &'a str)> = Vec::new();

    let mut root_name: Option<String> = None;
    let mut elements = 0u64;
    let mut chars = 0u64;
    let mut seg_len = 0u64;
    let mut seg_nonspace = false;

    let flush_seg = |chars: &mut u64, seg_len: &mut u64, seg_nonspace: &mut bool| {
        if *seg_nonspace {
            *chars += *seg_len;
        }
        *seg_len = 0;
        *seg_nonspace = false;
    };
    let add_text_run = |run: &str, seg_len: &mut u64, seg_nonspace: &mut bool| {
        let rb = run.as_bytes();
        let mut cp = 0u64;
        for &x in rb {
            cp += ((x & 0xC0) != 0x80) as u64;
        }
        let crlf = memchr::memmem::find_iter(rb, b"\r\n").count() as u64;
        *seg_len += cp - crlf;
        if !*seg_nonspace && run.chars().any(|c| !scan::py_isspace(c)) {
            *seg_nonspace = true;
        }
    };
    let rollback_ns = |undo_log: &mut Vec<NsUndo<'a>>,
                       mark: usize,
                       default_ns: &mut String,
                       prefix_map: &mut HashMap<&'a str, String>| {
        while undo_log.len() > mark {
            match undo_log.pop().unwrap() {
                NsUndo::Default(prev) => *default_ns = prev,
                NsUndo::Prefix(pfx, Some(prev)) => {
                    prefix_map.insert(pfx, prev);
                }
                NsUndo::Prefix(pfx, None) => {
                    prefix_map.remove(pfx);
                }
            }
        }
    };

    loop {
        if b.get(i) == Some(&b'<') && !matches!(b.get(i + 1), Some(b'!') | Some(b'?') | Some(b'/'))
        {
            flush_seg(&mut chars, &mut seg_len, &mut seg_nonspace);
            i += 1;
            let st = i;
            while i < b.len() {
                let ch = text[i..].chars().next().unwrap();
                if is_xml_ws(ch) || ch == '>' || ch == '/' {
                    break;
                }
                i += ch.len_utf8();
            }
            let el_name = &text[st..i];
            if el_name == "xmlns" || el_name.starts_with("xmlns:") {
                return Err(format!("invalid element QName `{el_name}`"));
            }
            let undo_mark = undo_log.len();
            prefixed_attrs.clear();
            let empty;
            loop {
                while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
                    i += 1;
                }
                if b.get(i) == Some(&b'>') {
                    i += 1;
                    empty = false;
                    break;
                }
                if b.get(i) == Some(&b'/') {
                    i += 2;
                    empty = true;
                    break;
                }
                let ast = i;
                while i < b.len() {
                    let ch = text[i..].chars().next().unwrap();
                    if is_xml_ws(ch) || ch == '=' {
                        break;
                    }
                    i += ch.len_utf8();
                }
                let attr_name = &text[ast..i];
                while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
                    i += 1;
                }
                i += 1; // '='
                while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
                    i += 1;
                }
                let q = b[i];
                i += 1;
                let vst = i;
                let q_end = memchr::memchr(q, &b[i..]).ok_or("unclosed attribute value")?;
                let raw_val = &text[vst..vst + q_end];
                i += q_end + 1;

                let val = unescape_attr_value(raw_val)?;
                if attr_name == "xmlns" {
                    if val == "http://www.w3.org/2000/xmlns/"
                        || val == "http://www.w3.org/XML/1998/namespace"
                    {
                        return Err(format!("reserved default namespace URI `{val}`"));
                    }
                    let prev = std::mem::replace(&mut default_ns, val);
                    undo_log.push(NsUndo::Default(prev));
                } else if let Some(pfx) = attr_name.strip_prefix("xmlns:") {
                    if pfx == "xmlns" {
                        return Err("illegal `xmlns:xmlns` declaration".into());
                    }
                    if val.is_empty() {
                        return Err(format!(
                            "prefix undeclaring `xmlns:{pfx}=\"\"` forbidden in XML 1.0"
                        ));
                    }
                    if val == "http://www.w3.org/2000/xmlns/" {
                        return Err("reserved xmlns namespace URI".into());
                    }
                    if (pfx == "xml") != (val == "http://www.w3.org/XML/1998/namespace") {
                        return Err(format!("invalid xml namespace binding for `{pfx}`"));
                    }
                    let prev = prefix_map.insert(pfx, val);
                    undo_log.push(NsUndo::Prefix(pfx, prev));
                } else if let Some((apfx, alocal)) = attr_name.split_once(':') {
                    prefixed_attrs.push((apfx, alocal));
                }
            }

            if let Some((epfx, elocal)) = el_name.split_once(':') {
                let Some(uri) = prefix_map.get(epfx).filter(|u| !u.is_empty()) else {
                    return Err(format!("unbound element namespace prefix `{epfx}`"));
                };
                if root_name.is_none() {
                    root_name = Some(format!("{{{uri}}}{elocal}"));
                }
            } else if root_name.is_none() {
                root_name = Some(if default_ns.is_empty() {
                    el_name.to_string()
                } else {
                    format!("{{{default_ns}}}{el_name}")
                });
            }

            if !prefixed_attrs.is_empty() {
                if prefixed_attrs.len() <= 8 {
                    let mut expanded_small: Vec<(&str, &str)> =
                        Vec::with_capacity(prefixed_attrs.len());
                    for &(apfx, alocal) in &prefixed_attrs {
                        let Some(uri) = prefix_map.get(apfx).filter(|u| !u.is_empty()) else {
                            return Err(format!("unbound attribute namespace prefix `{apfx}`"));
                        };
                        let pair = (uri.as_str(), alocal);
                        if expanded_small.contains(&pair) {
                            return Err(format!(
                                "duplicate expanded attribute `{{{}}}{alocal}`",
                                uri
                            ));
                        }
                        expanded_small.push(pair);
                    }
                } else {
                    let mut expanded_set: HashSet<(&str, &str)> =
                        HashSet::with_capacity(prefixed_attrs.len());
                    for &(apfx, alocal) in &prefixed_attrs {
                        let Some(uri) = prefix_map.get(apfx).filter(|u| !u.is_empty()) else {
                            return Err(format!("unbound attribute namespace prefix `{apfx}`"));
                        };
                        if !expanded_set.insert((uri.as_str(), alocal)) {
                            return Err(format!(
                                "duplicate expanded attribute `{{{}}}{alocal}`",
                                uri
                            ));
                        }
                    }
                }
            }

            if empty {
                elements += 1;
                rollback_ns(&mut undo_log, undo_mark, &mut default_ns, &mut prefix_map);
                if elem_stack.is_empty() {
                    break;
                }
            } else {
                elem_stack.push((el_name, undo_mark));
            }
            continue;
        }

        let Some(rel) = memchr::memchr2(b'<', b'&', &b[i..]) else {
            return Err("unclosed element before EOF".into());
        };
        if rel > 0 {
            let run = &text[i..i + rel];
            if memchr::memmem::find(run.as_bytes(), b"]]>").is_some() {
                return Err("`]]>` is not allowed in element text content".into());
            }
            add_text_run(run, &mut seg_len, &mut seg_nonspace);
            i += rel;
        }
        if b[i] == b'&' {
            let Some(semi) = memchr::memchr(b';', &b[i + 1..]) else {
                return Err("unterminated entity or character reference".into());
            };
            let ch = decode_xml_ref(&text[i + 1..i + 1 + semi])?;
            seg_len += 1;
            if !scan::py_isspace(ch) {
                seg_nonspace = true;
            }
            i += semi + 2;
            continue;
        }

        if b[i..].starts_with(b"<!--") {
            let end = memchr::memmem::find(&b[i + 4..], b"-->").ok_or("unclosed comment")?;
            i += 4 + end + 3;
        } else if b[i..].starts_with(b"<?") {
            let end = memchr::memmem::find(&b[i + 2..], b"?>").ok_or("unclosed PI")?;
            i += 2 + end + 2;
        } else if b[i..].starts_with(b"<![CDATA[") {
            let end = memchr::memmem::find(&b[i + 9..], b"]]>").ok_or("unclosed CDATA")?;
            add_text_run(&text[i + 9..i + 9 + end], &mut seg_len, &mut seg_nonspace);
            i += 9 + end + 3;
        } else if b[i..].starts_with(b"</") {
            i += 2;
            let st = i;
            while i < b.len() {
                let ch = text[i..].chars().next().unwrap();
                if is_xml_ws(ch) || ch == '>' {
                    break;
                }
                i += ch.len_utf8();
            }
            let close_name = &text[st..i];
            let end = memchr::memchr(b'>', &b[i..]).ok_or("unclosed end tag")?;
            i += end + 1;
            let Some((open_name, undo_mark)) = elem_stack.pop() else {
                return Err(format!("unexpected closing tag `</{close_name}>`"));
            };
            if open_name != close_name {
                return Err(format!(
                    "mismatched closing tag `</{close_name}>` for `<{open_name}>`"
                ));
            }
            flush_seg(&mut chars, &mut seg_len, &mut seg_nonspace);
            elements += 1;
            rollback_ns(&mut undo_log, undo_mark, &mut default_ns, &mut prefix_map);
            if elem_stack.is_empty() {
                break;
            }
        } else if b[i..].starts_with(b"<!DOCTYPE") {
            return Err("DOCTYPE declaration inside element content".into());
        }
    }

    while i < b.len() {
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if i >= b.len() {
            break;
        }
        if b[i..].starts_with(b"<!--") {
            let end = memchr::memmem::find(&b[i + 4..], b"-->").ok_or("unclosed comment")?;
            i += 4 + end + 3;
        } else if b[i..].starts_with(b"<?") {
            let end = memchr::memmem::find(&b[i + 2..], b"?>").ok_or("unclosed PI")?;
            i += 2 + end + 2;
        } else {
            return Err("unexpected content after root element".into());
        }
    }

    Ok((root_name.unwrap_or_default(), elements, chars))
}

fn parse_fallback(text: &str) -> Result<(String, u64, u64), String> {
    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let doc = roxmltree::Document::parse_with_options(text, opts).map_err(|e| e.to_string())?;
    let root_el = doc.root_element();
    let root = match root_el.tag_name().namespace() {
        Some(ns) if !ns.is_empty() => format!("{{{ns}}}{}", root_el.tag_name().name()),
        _ => root_el.tag_name().name().to_string(),
    };
    let (mut elements, mut chars) = (0u64, 0u64);
    scan::count_roxml_dom(root_el, &mut elements, &mut chars);
    Ok((root, elements, chars))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AuditOutcome {
    File(FileRes),
    EngineError(String),
}

fn audit_xml_bytes_checked(data: &[u8]) -> (AuditOutcome, Option<&'static str>) {
    let (verdict, partial) = scan::scan_bytes_with_partial(data);
    match verdict {
        scan::Verdict::Valid {
            root,
            elements,
            chars,
        } => (
            AuditOutcome::File(FileRes {
                root,
                elements,
                chars,
                error: String::new(),
            }),
            None,
        ),
        scan::Verdict::Defer(reason) => {
            // 실패가 확정되면 오류 앞까지의 부분 집계를 합계에 남긴다(파이썬 동작과 같음).
            let fail = |e: String| {
                AuditOutcome::File(FileRes {
                    root: partial.root.clone().unwrap_or_default(),
                    elements: partial.elements,
                    chars: partial.chars,
                    error: format!("xml-invalid: {reason} ({e})"),
                })
            };
            let (text, decl_end) = match decode_xml_text(data) {
                Ok(t) => t,
                Err(e) => return (fail(e), Some(reason)),
            };
            let has_doctype = has_doctype_decl(&text, decl_end);
            let (mut max_depth, xmlns_hits) = measure_nesting_and_xmlns(&text, decl_end);
            if has_doctype {
                // 엔티티 확장은 태그 측정으로 안 보인다: klaw-xml 의 스캐너(확장 합산)로
                // 다시 재어, 확장 깊이가 깊으면 아래 큰 스택 경로를 타게 한다(#15 NB-4).
                max_depth = max_depth.max(klaw_xml::xml_nesting_depth(&text));
            }

            // DOCTYPE이 없는 깊은 중첩·대량 이름공간 문서는 비재귀 반복 파서로 직접 검증해
            // roxmltree 호출 스택/ShortRange/u16 이름공간 상한 패닉을 원천 회피한다 (#13).
            if !has_doctype && (max_depth > 256 || xmlns_hits > 1024) {
                return match parse_iterative_no_dtd(&text, decl_end) {
                    Ok((root, elements, chars)) => (
                        AuditOutcome::File(FileRes {
                            root,
                            elements,
                            chars,
                            error: String::new(),
                        }),
                        Some(reason),
                    ),
                    Err(e) => (fail(e), Some(reason)),
                };
            }

            if !has_doctype {
                let roxml_res =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse_fallback(&text)));
                return match roxml_res {
                    Ok(Ok((root, elements, chars))) => (
                        AuditOutcome::File(FileRes {
                            root,
                            elements,
                            chars,
                            error: String::new(),
                        }),
                        Some(reason),
                    ),
                    Ok(Err(e)) if e.contains("more than 2^16 unique namespaces") => {
                        match parse_iterative_no_dtd(&text, decl_end) {
                            Ok((root, elements, chars)) => (
                                AuditOutcome::File(FileRes {
                                    root,
                                    elements,
                                    chars,
                                    error: String::new(),
                                }),
                                Some(reason),
                            ),
                            Err(ie) => (fail(ie), Some(reason)),
                        }
                    }
                    Ok(Err(e)) => (fail(e), Some(reason)),
                    Err(_) => match parse_iterative_no_dtd(&text, decl_end) {
                        Ok((root, elements, chars)) => (
                            AuditOutcome::File(FileRes {
                                root,
                                elements,
                                chars,
                                error: String::new(),
                            }),
                            Some(reason),
                        ),
                        Err(ie) => (fail(ie), Some(reason)),
                    },
                };
            }

            // DOCTYPE 보유 문서: 중첩 깊이가 깊을 때만 확장 스택 스레드에서 실행하고,
            // 스레드 생성 실패나 파서 내부 패닉은 절대 xml-invalid로 접지 않고 EngineError로 분리한다 (#13).
            let doctype_res: Result<Result<(String, u64, u64), String>, String> =
                if max_depth > 256 {
                    let owned = text.into_owned();
                    let stack_mib = ((max_depth / 128) + 16).min(1024);
                    match std::thread::Builder::new()
                        .stack_size(stack_mib << 20)
                        .spawn(move || parse_fallback(&owned))
                    {
                        Ok(h) => h
                            .join()
                            .map_err(|_| "DOCTYPE 폴백 파서 스레드 내부 패닉".to_string()),
                        Err(e) => Err(format!("DOCTYPE 폴백 스레드 생성 실패: {e}")),
                    }
                } else {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| parse_fallback(&text)))
                        .map_err(|_| "DOCTYPE 폴백 파서 내부 패닉".to_string())
                };

            match doctype_res {
                Ok(Ok((root, elements, chars))) => (
                    AuditOutcome::File(FileRes {
                        root,
                        elements,
                        chars,
                        error: String::new(),
                    }),
                    Some(reason),
                ),
                Ok(Err(e)) => (fail(e), Some(reason)),
                Err(engine_err) => (AuditOutcome::EngineError(engine_err), Some(reason)),
            }
        }
    }
}

#[cfg(test)]
fn audit_xml_bytes(data: &[u8]) -> FileRes {
    match audit_xml_bytes_checked(data).0 {
        AuditOutcome::File(res) => res,
        AuditOutcome::EngineError(err) => panic!("unexpected EngineError in audit_xml_bytes: {err}"),
    }
}

fn die(msg: &str) -> ! {
    eprintln!("klaw-audit: {msg}");
    std::process::exit(2);
}

fn cpu_count() -> usize {
    // 파이썬 3.12 os.cpu_count() = sysconf(_SC_NPROCESSORS_ONLN)
    let n = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    if n < 1 {
        1
    } else {
        n as usize
    }
}

fn is_file(p: &Path) -> bool {
    std::fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}
fn is_dir(p: &Path) -> bool {
    std::fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false)
}

/// 일반 파일만 연다. FIFO·장치 파일은 O_NONBLOCK으로 열어 막히지 않고 거부한다.
/// 연 뒤 열린 파일 자체의 유형을 확인해 검사-열기 사이 교체를 막는다.
fn open_regular(p: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(p)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    Ok(f)
}

fn read_regular(p: &Path) -> std::io::Result<Vec<u8>> {
    let mut f = open_regular(p)?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    Ok(buf)
}

/// 표준 출력 한 줄. 파이프가 닫혀도(EPIPE) 패닉하지 않는다. 계속 쓸 수 있으면 true.
fn write_line(w: &mut impl Write, line: &str) -> bool {
    writeln!(w, "{line}").is_ok()
}

/// XML 경로 수집. 비일반 파일(FIFO 등)인 `.xml`은 열지 않고 구조 오류로 남긴다.
/// UTF-8이 아닌 이름의 하위 디렉터리도 순회한다(그 아래 XML을 버리지 않음).
fn xml_files(dir: &Path, seen_inodes: &mut BTreeSet<(u64, u64)>) -> (Vec<PathBuf>, Vec<String>) {
    use std::os::unix::fs::MetadataExt;
    let mut out = Vec::new();
    let mut errs = Vec::new();
    let Ok(root_meta) = std::fs::symlink_metadata(dir) else {
        return (out, errs);
    };
    if root_meta.file_type().is_symlink() {
        match std::fs::metadata(dir) {
            Ok(md) if md.is_dir() => {}
            Ok(_) => {
                errs.push(format!("디렉터리가 아닌 심볼릭 링크: {}", dir.display()));
                return (out, errs);
            }
            Err(e) => {
                errs.push(format!("깨진 심볼릭 링크 {}: {e}", dir.display()));
                return (out, errs);
            }
        }
    } else if !root_meta.is_dir() {
        errs.push(format!("디렉터리가 아닌 경로: {}", dir.display()));
        return (out, errs);
    }

    let mut candidates: Vec<(bool, PathBuf, (u64, u64))> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let rd = match std::fs::read_dir(&d) {
            Ok(rd) => rd,
            Err(e) => {
                errs.push(format!("디렉터리 읽기 실패 {}: {e}", d.display()));
                continue;
            }
        };
        for ent_res in rd {
            let e = match ent_res {
                Ok(e) => e,
                Err(er) => {
                    errs.push(format!("항목 읽기 실패 {}: {er}", d.display()));
                    continue;
                }
            };
            let name = e.file_name();
            let p = e.path();
            let ft = match e.file_type() {
                Ok(ft) => ft,
                Err(er) => {
                    errs.push(format!("파일 유형 조회 실패 {}: {er}", p.display()));
                    continue;
                }
            };
            if ft.is_dir() {
                stack.push(p);
            } else if name.as_bytes().ends_with(b".xml") {
                if name.to_str().is_none() {
                    errs.push(format!("UTF-8 이 아닌 파일명: {}", p.display()));
                    continue;
                }
                // 심볼릭 링크는 대상이 일반 파일일 때만, 그 외 비일반 파일은 거부.
                match std::fs::metadata(&p) {
                    Ok(md) if md.is_file() => {
                        candidates.push((ft.is_symlink(), p, (md.dev(), md.ino())));
                    }
                    Ok(_) => errs.push(format!("일반 파일이 아닌 XML: {}", p.display())),
                    Err(er) => errs.push(format!("깨진 심볼릭 링크 {}: {er}", p.display())),
                }
            } else if ft.is_symlink() {
                match std::fs::metadata(&p) {
                    Err(_) => errs.push(format!("깨진 심볼릭 링크: {}", p.display())),
                    Ok(md) if md.is_dir() => errs.push(format!(
                        "하위 디렉터리 심볼릭 링크는 순회하지 않음: {}",
                        p.display()
                    )),
                    Ok(_) => {}
                }
            }
        }
    }
    // 실제 일반 파일을 먼저 등록하고, 같은 실제 파일을 가리키는 심볼릭 링크 XML 은 이중 계수하지 않는다 (#10).
    candidates.sort_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| {
            let ka: Vec<&[u8]> = a.1.as_os_str().as_bytes().split(|&c| c == b'/').collect();
            let kb: Vec<&[u8]> = b.1.as_os_str().as_bytes().split(|&c| c == b'/').collect();
            ka.cmp(&kb)
        })
    });
    // 전역 seen_inodes 로 카테고리·body/list 교차 심볼릭 링크 이중 계수를 차단한다 (#10).
    // 하드링크(!is_sym)는 의도적으로 경로별 실파일로 계수한다.
    for (is_sym, p, ino_key) in candidates {
        if is_sym && !seen_inodes.insert(ino_key) {
            errs.push(format!("중복 대상을 가리키는 심볼릭 링크 XML 제외: {}", p.display()));
            continue;
        }
        seen_inodes.insert(ino_key);
        out.push(p);
    }
    out.sort_by(|a, b| {
        let ka: Vec<&[u8]> = a.as_os_str().as_bytes().split(|&c| c == b'/').collect();
        let kb: Vec<&[u8]> = b.as_os_str().as_bytes().split(|&c| c == b'/').collect();
        ka.cmp(&kb)
    });
    (out, errs)
}

struct JsonlIds {
    count: u64,
    /// serial(없으면 id) 값 -> 등장 횟수
    ids: BTreeMap<String, u64>,
    /// serial/id 문자열 칸이 없는 레코드 수
    missing_id: u64,
}

/// JSON 문자열 하나를 읽어 이스케이프를 푼 값을 돌려준다. `i`는 여는 따옴표 위치.
fn read_json_string(s: &str, i: &mut usize) -> Option<String> {
    let b = s.as_bytes();
    if b.get(*i) != Some(&b'"') {
        return None;
    }
    *i += 1;
    let mut out = String::new();
    let mut seg_start = *i;
    while *i < b.len() {
        match b[*i] {
            b'"' => {
                out.push_str(&s[seg_start..*i]);
                *i += 1;
                return Some(out);
            }
            b'\\' => {
                out.push_str(&s[seg_start..*i]);
                *i += 1;
                let e = *b.get(*i)?;
                *i += 1;
                match e {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{8}'),
                    b'f' => out.push('\u{c}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let hex = |b: &[u8], i: &mut usize| -> Option<u32> {
                            let mut v = 0u32;
                            for _ in 0..4 {
                                let d = (*b.get(*i)? as char).to_digit(16)?;
                                v = v * 16 + d;
                                *i += 1;
                            }
                            Some(v)
                        };
                        let hi = hex(b, i)?;
                        if (0xD800..0xDC00).contains(&hi) {
                            if b.get(*i) == Some(&b'\\') && b.get(*i + 1) == Some(&b'u') {
                                *i += 2;
                                let lo = hex(b, i)?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return None;
                                }
                                let c = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                                out.push(char::from_u32(c)?);
                            } else {
                                return None;
                            }
                        } else if (0xDC00..0xE000).contains(&hi) {
                            return None;
                        } else {
                            out.push(char::from_u32(hi)?);
                        }
                    }
                    _ => return None,
                }
                seg_start = *i;
            }
            _ => {
                // `"`와 `\`는 ASCII라 멀티바이트 UTF-8 내부에 나타나지 않으므로 경계가 유지된다.
                *i += 1;
            }
        }
    }
    None
}

/// 최상위 객체에서 serial(serial 키가 아예 없을 때만 id) 비어 있지 않은 문자열 칸을 뽑는다.
/// serial 키가 존재하면서 비문자열·빈 문자열이면 id로 침묵 대체하지 않고 None을 돌려준다 (#10).
fn record_id(line: &str) -> Option<String> {
    let b = line.as_bytes();
    let mut i = 0usize;
    let skip_ws = |i: &mut usize| {
        while *i < b.len() && matches!(b[*i], b' ' | b'\t' | b'\r' | b'\n') {
            *i += 1;
        }
    };
    skip_ws(&mut i);
    if b.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    let (mut serial, mut id) = (None, None);
    let mut saw_serial_key = false;
    loop {
        skip_ws(&mut i);
        if b.get(i) == Some(&b'}') {
            break;
        }
        let key = read_json_string(line, &mut i)?;
        skip_ws(&mut i);
        if b.get(i) != Some(&b':') {
            return None;
        }
        i += 1;
        skip_ws(&mut i);
        if key == "serial" {
            saw_serial_key = true;
            if b.get(i) == Some(&b'"') {
                let v = read_json_string(line, &mut i)?;
                serial = Some(v);
            } else {
                serial = None;
                let mut depth = 0i32;
                loop {
                    match b.get(i) {
                        None => return None,
                        Some(b'"') => {
                            read_json_string(line, &mut i)?;
                        }
                        Some(b'{') | Some(b'[') => {
                            depth += 1;
                            i += 1;
                        }
                        Some(b'}') | Some(b']') => {
                            if depth == 0 {
                                break;
                            }
                            depth -= 1;
                            i += 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        Some(b',') if depth == 0 => break,
                        Some(_) => i += 1,
                    }
                }
            }
        } else if key == "id" && b.get(i) == Some(&b'"') {
            let v = read_json_string(line, &mut i)?;
            id = Some(v);
        } else {
            // 값 하나를 건너뛴다(문자열·숫자·리터럴·중첩 구조).
            let mut depth = 0i32;
            loop {
                match b.get(i) {
                    None => return None,
                    Some(b'"') => {
                        read_json_string(line, &mut i)?;
                    }
                    Some(b'{') | Some(b'[') => {
                        depth += 1;
                        i += 1;
                    }
                    Some(b'}') | Some(b']') => {
                        if depth == 0 {
                            break;
                        }
                        depth -= 1;
                        i += 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    Some(b',') if depth == 0 => break,
                    Some(_) => i += 1,
                }
            }
        }
        skip_ws(&mut i);
        match b.get(i) {
            Some(b',') => i += 1,
            Some(b'}') => break,
            _ => return None,
        }
    }
    if saw_serial_key {
        serial.filter(|v| !v.is_empty())
    } else {
        id.filter(|v| !v.is_empty())
    }
}

/// JSONL 레코드 집계와 serial 집합(빈 줄·비UTF-8·비JSON 객체·비일반 파일 거부, 첫 줄 UTF-8 BOM 허용).
fn audit_jsonl_records(p: &Path, required: bool) -> Result<JsonlIds, String> {
    match std::fs::symlink_metadata(p) {
        Err(_) => {
            if required {
                return Err(format!("필수 파일 없음: {}", file_name(p)));
            }
            return Ok(JsonlIds {
                count: 0,
                ids: BTreeMap::new(),
                missing_id: 0,
            });
        }
        Ok(_) => {
            if !is_file(p) {
                return Err(format!("일반 파일이 아님: {}", file_name(p)));
            }
        }
    }
    let f = open_regular(p).map_err(|e| format!("열기 실패 {}: {e}", file_name(p)))?;
    let mut r = BufReader::with_capacity(1 << 20, f);
    let mut out = JsonlIds {
        count: 0,
        ids: BTreeMap::new(),
        missing_id: 0,
    };
    let mut line_no = 0u64;
    let mut first_chunk = true;
    let mut empty_line_err: Option<String> = None;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let read_n = r
            .read_until(b'\n', &mut buf)
            .map_err(|e| format!("읽기 실패 {}: {e}", file_name(p)))?;
        if read_n == 0 {
            break;
        }
        let slice = if first_chunk {
            first_chunk = false;
            buf.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&buf)
        } else {
            &buf
        };
        let stripped = slice.strip_suffix(b"\n").unwrap_or(slice);
        let stripped = stripped.strip_suffix(b"\r").unwrap_or(stripped);
        if stripped.is_empty() {
            line_no += 1;
            if empty_line_err.is_none() {
                empty_line_err = Some(format!("{} {line_no}행 빈 줄", file_name(p)));
            }
            continue;
        }
        for seg in stripped.split(|&b| b == b'\r') {
            line_no += 1;
            let s = std::str::from_utf8(seg)
                .map_err(|e| format!("{} {line_no}행 UTF-8 오류: {e}", file_name(p)))?;
            if s.trim().is_empty() {
                if empty_line_err.is_none() {
                    empty_line_err = Some(format!("{} {line_no}행 빈 줄", file_name(p)));
                }
                continue;
            }
            if !json::is_valid_json_object_line(s) {
                return Err(format!(
                    "{} {line_no}행 유효하지 않은 JSON 객체",
                    file_name(p)
                ));
            }
            match record_id(s) {
                Some(v) => *out.ids.entry(v).or_insert(0) += 1,
                None => out.missing_id += 1,
            }
            out.count += 1;
        }
    }
    if out.count == 0 && !required {
        return Ok(out);
    }
    if let Some(err) = empty_line_err {
        return Err(err);
    }
    if required && out.count == 0 {
        return Err(format!("필수 파일 레코드 0건: {}", file_name(p)));
    }
    Ok(out)
}

/// 파일들에 미리 읽기(posix_fadvise WILLNEED)를 건다. 결과에는 영향이 없다(커널 페이지 캐시만 채움).
fn advise(paths: &[&Path]) {
    use std::os::unix::io::AsRawFd;
    for p in paths {
        if let Ok(f) = open_regular(p) {
            unsafe {
                libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_WILLNEED);
            }
        }
    }
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// 파일 스캔 집계. 오류 예시는 카테고리 기준 상대 경로로 적어 동명 파일을 구분하고,
/// 20건 상한을 넘겨 생략한 건수를 함께 남긴다.
fn summarize(base: &Path, paths: &[PathBuf], res: &[FileRes]) -> J {
    let mut roots: BTreeMap<String, u64> = BTreeMap::new();
    let (mut valid, mut invalid, mut elements, mut chars) = (0u64, 0u64, 0u64, 0u64);
    let mut errors = Vec::new();
    for (p, r) in paths.iter().zip(res) {
        elements += r.elements;
        chars += r.chars;
        if !r.error.is_empty() {
            invalid += 1;
            if errors.len() < 20 {
                let rel = p
                    .strip_prefix(base)
                    .map(|x| x.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| file_name(p));
                errors.push(J::obj(vec![
                    ("file", J::Str(rel)),
                    ("error", J::Str(r.error.clone())),
                ]));
            }
        } else {
            valid += 1;
            *roots.entry(r.root.clone()).or_insert(0) += 1;
        }
    }
    let omitted = invalid.saturating_sub(errors.len() as u64);
    J::obj(vec![
        ("files", J::Int(paths.len() as i64)),
        ("xml_valid", J::Int(valid as i64)),
        ("xml_invalid", J::Int(invalid as i64)),
        (
            "root_tags",
            J::Obj(
                roots
                    .into_iter()
                    .map(|(k, v)| (k, J::Int(v as i64)))
                    .collect(),
            ),
        ),
        ("elements", J::Int(elements as i64)),
        ("text_characters", J::Int(chars as i64)),
        ("error_examples", J::Arr(errors)),
        ("error_examples_omitted", J::Int(omitted as i64)),
    ])
}

fn cmd_scan(files: &[PathBuf]) -> i32 {
    if files.is_empty() {
        eprintln!("klaw-audit: scan 대상 파일 인자가 필요합니다");
        return 2;
    }
    let out = std::io::stdout();
    let mut out = out.lock();
    let mut exit_code = 0;
    for p in files {
        let shown = p.to_string_lossy().into_owned();
        let line = match read_regular(p) {
            Err(e) => {
                exit_code = exit_code.max(1);
                let msg = match std::fs::metadata(p) {
                    Ok(md) if md.is_dir() => "io: Is a directory".to_string(),
                    Ok(md) if !md.is_file() => "io: not a regular file".to_string(),
                    _ => format!("io: {e}"),
                };
                J::obj(vec![
                    ("file", J::Str(shown)),
                    ("defer", J::Str(msg.clone())),
                    ("error", J::Str(msg)),
                ])
            }
            Ok(data) => match audit_xml_bytes_checked(&data) {
                (AuditOutcome::File(res), None) => J::obj(vec![
                    ("file", J::Str(shown)),
                    ("root", J::Str(res.root)),
                    ("elements", J::Int(res.elements as i64)),
                    ("chars", J::Int(res.chars as i64)),
                ]),
                (AuditOutcome::File(res), Some(why)) if res.error.is_empty() => J::obj(vec![
                    ("file", J::Str(shown)),
                    ("root", J::Str(res.root)),
                    ("elements", J::Int(res.elements as i64)),
                    ("chars", J::Int(res.chars as i64)),
                    ("defer", J::Str(why.to_string())),
                ]),
                (AuditOutcome::File(res), Some(why)) => {
                    exit_code = exit_code.max(1);
                    J::obj(vec![
                        ("file", J::Str(shown)),
                        ("defer", J::Str(why.to_string())),
                        ("error", J::Str(res.error)),
                    ])
                }
                (AuditOutcome::EngineError(err), why_opt) => {
                    exit_code = 2;
                    J::obj(vec![
                        ("file", J::Str(shown)),
                        ("defer", J::Str(why_opt.unwrap_or("engine-error").to_string())),
                        ("internal_error", J::Str(err)),
                    ])
                }
            },
        };
        if !write_line(&mut out, &line.compact()) {
            break; // EPIPE: 더 쓰지 않고 종료 코드만 유지
        }
    }
    exit_code
}

/// 출력 디렉터리의 절대 경로(없으면 존재하는 가장 깊은 조상을 canonicalize 해 나머지를 붙인다). 스냅샷 안 출력 제외용.
fn absolute_normalized(p: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(p) {
        return c;
    }
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(p)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c.as_os_str()),
        }
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut probe = out.as_path();
    while let Some(name) = probe.file_name() {
        let Some(parent) = probe.parent() else {
            break;
        };
        tail.push(name.to_os_string());
        if let Ok(mut canon_parent) = std::fs::canonicalize(parent) {
            for part in tail.into_iter().rev() {
                canon_parent.push(part);
            }
            return canon_parent;
        }
        probe = parent;
    }
    out
}

/// `root` 아래 상대 경로 구성 요소 중 하나라도 심볼릭 링크이면 true (디렉터리 링크 경유 파일 포함).
fn path_traverses_symlink(root: &Path, p: &Path) -> bool {
    let Ok(rel) = p.strip_prefix(root) else {
        return std::fs::symlink_metadata(p)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
    };
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        cur.push(comp.as_os_str());
        if std::fs::symlink_metadata(&cur)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

/// 유일한 임시 파일(create_new + O_NOFOLLOW)에 쓰고 동기화한 뒤 rename한다.
/// 미리 심은 심볼릭 링크를 따라가지 않고, 동시 실행끼리 임시 파일을 다투지 않는다.
fn write_atomic(out: &Path, text: &str) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let output = out.join("source_audit.json");
    let mut last_err = String::new();
    for attempt in 0..100u32 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = out.join(format!(
            ".source_audit.json.tmp-{}-{nanos}-{attempt}",
            std::process::id()
        ));
        let mut f = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = e.to_string();
                continue;
            }
            Err(e) => return Err(e.to_string()),
        };
        let r = f
            .write_all(text.as_bytes())
            .and_then(|_| f.sync_all())
            .map_err(|e| e.to_string());
        drop(f);
        if let Err(e) = r {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        match std::fs::rename(&tmp, &output) {
            Ok(()) => {
                if let Ok(d) = std::fs::File::open(out) {
                    let _ = d.sync_all();
                }
                return Ok(());
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e.to_string());
            }
        }
    }
    Err(format!("임시 파일 생성 실패: {last_err}"))
}

fn sample_ids<'a>(ids: impl Iterator<Item = &'a String>) -> String {
    let v: Vec<&str> = ids.take(5).map(|s| s.as_str()).collect();
    v.join(", ")
}

/// `--out`이 스냅샷 자신·카테고리 하위 구조와 충돌하거나 일반 파일이 아닌지 검증한다.
fn validate_out_path(out: &Path, snap: Option<&Path>) -> Result<PathBuf, (i32, String)> {
    let out_abs = absolute_normalized(out);
    if std::fs::symlink_metadata(out).is_ok() && !is_dir(out) {
        return Err((
            2,
            format!("--out 경로가 디렉터리가 아닙니다: {}", out.display()),
        ));
    }
    if let Some(snapshot) = snap {
        let snap_abs = absolute_normalized(snapshot);
        let same_as_snap = out_abs == snap_abs
            || match (std::fs::canonicalize(out), std::fs::canonicalize(snapshot)) {
                (Ok(c), Ok(s)) => c == s,
                _ => false,
            };
        if same_as_snap {
            return Err((
                2,
                format!(
                    "--out 경로가 스냅샷 루트와 같아 스냅샷을 오염시킵니다: {}",
                    out.display()
                ),
            ));
        }
        let snap_canon = std::fs::canonicalize(snapshot).unwrap_or_else(|_| snap_abs.clone());
        for base_snap in [&snap_abs, &snap_canon] {
            if out_abs == *base_snap {
                return Err((
                    2,
                    format!(
                        "--out 경로가 스냅샷 루트와 같아 스냅샷을 오염시킵니다: {}",
                        out.display()
                    ),
                ));
            }
            if out_abs.starts_with(base_snap) {
                let is_direct_child = out_abs.parent() == Some(base_snap.as_path());
                let collides_with_category = std::fs::symlink_metadata(&out_abs).is_ok()
                    && (out_abs.join("catalog.jsonl").exists()
                        || out_abs.join("manifest.jsonl").exists()
                        || out_abs.join("unavailable.jsonl").exists()
                        || out_abs.join("body").exists()
                        || out_abs.join("list").exists());
                if !is_direct_child || collides_with_category {
                    return Err((
                        2,
                        format!(
                            "--out 경로가 스냅샷 하위 구조를 오염시킵니다: {}",
                            out.display()
                        ),
                    ));
                }
            }
        }
    }
    Ok(out_abs)
}

/// 스냅샷과 충돌하지 않는 출력 디렉터리에서 이전 실행의 `source_audit.json`을 제거한다 (#13, INV-07).
/// 실행이 중간에 종료 코드 1·2로 중단되더라도 낡은 결과 파일이 현재 결과처럼 남지 않게 한다.
fn purge_validated_stale_output(out: &Path) -> Result<(), (i32, String)> {
    let target = out.join("source_audit.json");
    match std::fs::symlink_metadata(&target) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) if std::fs::symlink_metadata(out).is_err() => Ok(()),
        Err(e) => Err((
            2,
            format!(
                "이전 source_audit.json 상태 확인 실패 ({}): {e}",
                target.display()
            ),
        )),
        Ok(md) => {
            if md.is_dir() {
                return Err((
                    2,
                    format!(
                        "이전 source_audit.json 경로가 디렉터리라 정리할 수 없습니다: {}",
                        target.display()
                    ),
                ));
            }
            std::fs::remove_file(&target).map_err(|e| {
                (
                    2,
                    format!(
                        "이전 source_audit.json 제거 실패 ({}): {e}",
                        target.display()
                    ),
                )
            })
        }
    }
}

fn best_effort_purge_stale_output(out: &Path, snap: Option<&Path>) {
    if validate_out_path(out, snap).is_ok() {
        if let Err((_, msg)) = purge_validated_stale_output(out) {
            eprintln!("klaw-audit: {msg}");
        }
    }
}

fn run_snapshot_audit(
    snapshot: &Path,
    out: &Path,
    max_workers: usize,
    scope: &[String],
    prefetch: usize,
) -> Result<i32, (i32, String)> {
    let out_abs = validate_out_path(out, Some(snapshot))?;
    purge_validated_stale_output(out)?;
    // 하위 디렉터리 중 카테고리 모양(catalog.jsonl 또는 body/list 보유)이 있으면 스냅샷 루트로 본다.
    // 그래야 body·list·catalog.jsonl이라는 이름의 카테고리도 오거부하지 않는다.
    let mut has_category_shape = false;
    if let Ok(rd) = std::fs::read_dir(snapshot) {
        for e in rd.flatten() {
            let p = e.path();
            if is_dir(&p)
                && (p.join("catalog.jsonl").exists()
                    || p.join("body").exists()
                    || p.join("list").exists())
            {
                has_category_shape = true;
                break;
            }
        }
    }
    if !has_category_shape {
        for marker in [
            "catalog.jsonl",
            "manifest.jsonl",
            "unavailable.jsonl",
            "body",
            "list",
        ] {
            if std::fs::symlink_metadata(snapshot.join(marker)).is_ok() {
                return Err((
                    1,
                    format!(
                        "스냅샷 루트가 아닌 카테고리 디렉터리가 지정되었습니다 ({marker} 존재): {}",
                        snapshot.display()
                    ),
                ));
            }
        }
    }

    let mut categories: Vec<(String, PathBuf)> = Vec::new();
    let mut structural_errors: Vec<String> = Vec::new();
    let mut seen_canonical: BTreeMap<PathBuf, String> = BTreeMap::new();
    let rd = std::fs::read_dir(snapshot).map_err(|e| (2, format!("{e}")))?;
    let mut root_entries = Vec::new();
    for ent_res in rd {
        let e = ent_res.map_err(|er| (2, format!("{er}")))?;
        let os_name = e.file_name();
        let p = e.path();
        let ft = e.file_type();
        let is_symlink = ft.as_ref().map(|f| f.is_symlink()).unwrap_or(false);
        root_entries.push((is_symlink, os_name, p, ft));
    }
    // 실제 디렉터리가 심볼릭 링크보다 먼저 처리되고, 같은 종류 안에서는 이름순으로 결정적이어야 한다.
    root_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.as_bytes().cmp(b.1.as_bytes())));
    for (_, os_name, p, ft_res) in root_entries {
        let Some(name_str) = os_name.to_str() else {
            return Err((
                2,
                format!("UTF-8 이 아닌 카테고리명: {}", p.display()),
            ));
        };
        if absolute_normalized(&p) == out_abs {
            continue; // 스냅샷 안 출력 디렉터리는 카테고리가 아니다
        }
        if name_str.starts_with('.') {
            structural_errors.push(format!("숨김 항목이 스냅샷 루트에 있음: {name_str}"));
            continue;
        }
        match ft_res {
            Ok(ft) if ft.is_symlink() && std::fs::metadata(&p).is_err() => {
                structural_errors.push(format!("깨진 카테고리 심볼릭 링크: {name_str}"));
                continue;
            }
            Ok(_) => {}
            Err(er) => {
                structural_errors.push(format!("항목 유형 조회 실패 {name_str}: {er}"));
                continue;
            }
        }
        if is_dir(&p) {
            // 같은 실제 디렉터리를 가리키는 카테고리(심볼릭 링크 등)는 이중 계수하지 않는다.
            let snapshot_canon = std::fs::canonicalize(snapshot).unwrap_or_else(|_| snapshot.to_path_buf());
            if let Ok(canon) = std::fs::canonicalize(&p) {
                if canon == snapshot_canon || snapshot_canon.starts_with(&canon) {
                    structural_errors
                        .push(format!("카테고리가 스냅샷 자신·조상을 가리킴: {name_str}"));
                    continue;
                }
                if let Some(prev) = seen_canonical.get(&canon) {
                    structural_errors.push(format!(
                        "카테고리 {name_str}가 {prev}와 같은 디렉터리를 가리켜 제외함"
                    ));
                    continue;
                }
                seen_canonical.insert(canon, name_str.to_string());
            }
            categories.push((name_str.to_string(), p));
        } else {
            structural_errors.push(format!("스냅샷 루트에 카테고리가 아닌 항목: {name_str}"));
        }
    }
    categories.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    // 의미 범위(#13): 빈 값·공백·빈 `+` 조각·내부 중복·중복 선언·없는 카테고리를 구조 오류로 드러내고,
    // 검증을 통과한 항목만 `semantic_scope`에 기록한다(거부된 원본 항목은 `invalid_semantic_scope`로 분리).
    let mut valid_scope: Vec<String> = Vec::new();
    let mut invalid_scope: Vec<String> = Vec::new();
    let mut scoped_categories: BTreeSet<String> = BTreeSet::new();
    {
        let cat_names: BTreeSet<&str> = categories.iter().map(|(n, _)| n.as_str()).collect();
        let mut seen_raw_scope: BTreeSet<&str> = BTreeSet::new();
        let mut seen_canonical_scope: BTreeSet<String> = BTreeSet::new();
        for sc in scope {
            if sc.trim().is_empty() {
                structural_errors.push("semantic-scope 빈 값".to_string());
                invalid_scope.push(sc.clone());
                continue;
            }
            if sc.chars().any(|c| c.is_whitespace()) {
                structural_errors.push(format!("semantic-scope 공백 포함: {sc}"));
                invalid_scope.push(sc.clone());
                continue;
            }
            if !seen_raw_scope.insert(sc.as_str()) {
                structural_errors.push(format!("semantic-scope 중복: {sc}"));
                invalid_scope.push(sc.clone());
                continue;
            }
            let parts: Vec<&str> = sc.split('+').collect();
            if parts.iter().any(|p| p.is_empty()) {
                structural_errors.push(format!("semantic-scope 빈 구분 조각: {sc}"));
                invalid_scope.push(sc.clone());
                continue;
            }
            let mut part_set: BTreeSet<&str> = BTreeSet::new();
            let mut dup_part = None;
            for &part in &parts {
                if !part_set.insert(part) {
                    dup_part = Some(part);
                    break;
                }
            }
            if let Some(dp) = dup_part {
                structural_errors.push(format!(
                    "semantic-scope 내부 카테고리 중복: {sc} ({dp})"
                ));
                invalid_scope.push(sc.clone());
                continue;
            }
            let mut missing_any = false;
            for &part in &parts {
                if !cat_names.contains(part) {
                    structural_errors.push(format!(
                        "semantic-scope {sc}의 {part} 카테고리가 스냅샷에 없음"
                    ));
                    missing_any = true;
                }
            }
            if missing_any {
                invalid_scope.push(sc.clone());
                continue;
            }
            let canon_key = part_set.iter().copied().collect::<Vec<_>>().join("+");
            if !seen_canonical_scope.insert(canon_key) {
                structural_errors.push(format!("semantic-scope 중복 조합: {sc}"));
                invalid_scope.push(sc.clone());
                continue;
            }
            for &part in &parts {
                scoped_categories.insert(part.to_string());
            }
            valid_scope.push(sc.clone());
        }
    }

    let mut lists: Vec<(Vec<PathBuf>, Vec<PathBuf>)> = Vec::with_capacity(categories.len());
    // 실제 body/list 디렉터리를 먼저 등록해 심볼릭 링크 body/list 이중 계수를 막는다 (#10).
    let mut seen_xml_dirs: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut seen_xml_inodes: BTreeSet<(u64, u64)> = BTreeSet::new();
    let snapshot_canon = std::fs::canonicalize(snapshot).unwrap_or_else(|_| snapshot.to_path_buf());
    for (cname, cpath) in &categories {
        for sub in ["body", "list"] {
            let sp = cpath.join(sub);
            if let Ok(md) = std::fs::symlink_metadata(&sp) {
                if !md.file_type().is_symlink() && md.is_dir() {
                    if let Ok(canon) = std::fs::canonicalize(&sp) {
                        seen_xml_dirs
                            .entry(canon)
                            .or_insert_with(|| format!("{cname}/{sub}"));
                    }
                }
            }
        }
    }
    for (cname, cpath) in &categories {
        // list는 모든 카테고리, body는 list-only인 licbyl을 빼고 있어야 한다.
        if std::fs::symlink_metadata(cpath.join("list")).is_err() {
            structural_errors.push(format!("{cname}: list 폴더 없음"));
        }
        if cname != "licbyl" && std::fs::symlink_metadata(cpath.join("body")).is_err() {
            structural_errors.push(format!("{cname}: body 폴더 없음"));
        }
        let mut collect_sub = |sub: &str| -> Vec<PathBuf> {
            let sp = cpath.join(sub);
            let label = format!("{cname}/{sub}");
            if let Ok(sm) = std::fs::symlink_metadata(&sp) {
                if sm.file_type().is_symlink() && is_dir(&sp) {
                    if let Ok(canon) = std::fs::canonicalize(&sp) {
                        if canon == snapshot_canon || snapshot_canon.starts_with(&canon) {
                            structural_errors.push(format!(
                                "{label} 심볼릭 링크가 스냅샷 자신·조상을 가리킴"
                            ));
                            return Vec::new();
                        }
                        if let Some((_, prev)) =
                            seen_xml_dirs.iter().find(|(dir_canon, prev_label)| {
                                *prev_label != &label
                                    && (canon == **dir_canon
                                        || canon.starts_with(*dir_canon)
                                        || dir_canon.starts_with(&canon))
                            })
                        {
                            structural_errors.push(format!(
                                "{label}가 {prev}와 같거나 겹치는 디렉터리를 가리켜 제외함"
                            ));
                            return Vec::new();
                        }
                        seen_xml_dirs.insert(canon, label);
                    }
                }
            }
            let (files, errs) = xml_files(&sp, &mut seen_xml_inodes);
            for er in errs {
                structural_errors.push(format!("{cname}: {er}"));
            }
            files
        };
        let bf = collect_sub("body");
        let lf = collect_sub("list");
        lists.push((bf, lf));
    }

    // Order-independent global dedup: a symlink collected before its real
    // file (earlier category/body/list) must not double-count. Real files
    // (including hardlinks, counted per path by policy) always stay; a
    // symlink whose inode also appears as a real file, or as an earlier
    // symlink, is excluded with a structural error.
    {
        use std::os::unix::fs::MetadataExt;
        let mut real_inodes: BTreeSet<(u64, u64)> = BTreeSet::new();
        for (bf, lf) in &lists {
            for p in bf.iter().chain(lf.iter()) {
                let via_sym = path_traverses_symlink(snapshot, p);
                if !via_sym {
                    if let Ok(md) = std::fs::metadata(p) {
                        real_inodes.insert((md.dev(), md.ino()));
                    }
                }
            }
        }
        let mut seen_sym_inodes: BTreeSet<(u64, u64)> = BTreeSet::new();
        for (bf, lf) in &mut lists {
            for files in [bf, lf] {
                files.retain(|p| {
                    let via_sym = path_traverses_symlink(snapshot, p);
                    if !via_sym {
                        return true;
                    }
                    let Ok(md) = std::fs::metadata(p) else {
                        return true;
                    };
                    let key = (md.dev(), md.ino());
                    if real_inodes.contains(&key) || !seen_sym_inodes.insert(key) {
                        structural_errors.push(format!(
                            "중복 대상을 가리키는 심볼릭 링크 XML 제외: {}",
                            p.display()
                        ));
                        false
                    } else {
                        true
                    }
                });
            }
        }
    }

    let all: Vec<&Path> = lists
        .iter()
        .flat_map(|(b, l)| b.iter().chain(l.iter()))
        .map(|p| p.as_path())
        .collect();
    let window = if prefetch > 0 {
        prefetch
    } else {
        all.len().max(1)
    };
    let mut verdicts: Vec<FileRes> = Vec::with_capacity(all.len());
    let chunks: Vec<&[&Path]> = all.chunks(window).collect();
    let mut pending: Option<std::thread::JoinHandle<()>> = None;
    if prefetch > 0 && !chunks.is_empty() {
        advise(chunks[0]);
    }
    for (ci, chunk) in chunks.iter().enumerate() {
        if let Some(h) = pending.take() {
            let _ = h.join();
        }
        if prefetch > 0 {
            if let Some(next) = chunks.get(ci + 1) {
                let next: Vec<PathBuf> = next.iter().map(|p| p.to_path_buf()).collect();
                pending = Some(std::thread::spawn(move || {
                    let refs: Vec<&Path> = next.iter().map(|p| p.as_path()).collect();
                    advise(&refs);
                }));
            }
        }
        let part: Vec<Result<FileRes, String>> = chunk
            .par_iter()
            .with_min_len(8)
            .map(|p| match read_regular(p) {
                Err(e) => Ok(FileRes {
                    error: format!("io: {e}"),
                    ..Default::default()
                }),
                Ok(data) => match audit_xml_bytes_checked(&data).0 {
                    AuditOutcome::File(res) => Ok(res),
                    AuditOutcome::EngineError(err) => {
                        Err(format!("내부 폴백 파서 오류 ({}): {err}", p.display()))
                    }
                },
            })
            .collect();
        for item in part {
            match item {
                Ok(res) => verdicts.push(res),
                Err(engine_err) => {
                    if let Some(h) = pending.take() {
                        let _ = h.join();
                    }
                    return Err((2, engine_err));
                }
            }
        }
    }
    if let Some(h) = pending.take() {
        let _ = h.join();
    }
    let results = verdicts;
    let deferred = results.iter().filter(|r| !r.error.is_empty()).count();
    eprintln!("[klaw-audit] files={} invalid={}", all.len(), deferred);

    let mut cats: Vec<(String, J)> = Vec::new();
    let mut invalid_total = 0i64;
    let mut off = 0usize;
    for ((name, c), (bf, lf)) in categories.iter().zip(&lists) {
        let body = summarize(c, bf, &results[off..off + bf.len()]);
        off += bf.len();
        let listing = summarize(c, lf, &results[off..off + lf.len()]);
        off += lf.len();

        let mut load = |file: &str, required: bool| -> Option<JsonlIds> {
            match audit_jsonl_records(&c.join(file), required) {
                Ok(v) => {
                    if v.missing_id > 0 {
                        structural_errors.push(format!(
                            "{name}: {file}에 serial/id 없는 레코드 {}건",
                            v.missing_id
                        ));
                    }
                    let dups: Vec<&String> = v
                        .ids
                        .iter()
                        .filter(|(_, n)| **n > 1)
                        .map(|(k, _)| k)
                        .collect();
                    if !dups.is_empty() {
                        structural_errors.push(format!(
                            "{name}: {file} 중복 serial {}건 (예: {})",
                            dups.len(),
                            sample_ids(dups.into_iter())
                        ));
                    }
                    Some(v)
                }
                Err(e) => {
                    structural_errors.push(format!("{name}: {e}"));
                    None
                }
            }
        };
        let manifest_exists = std::fs::symlink_metadata(c.join("manifest.jsonl")).is_ok();
        let catalog = load("catalog.jsonl", true);
        let unavailable = load("unavailable.jsonl", false);
        let manifest = load("manifest.jsonl", false);
        let catalog_n = catalog.as_ref().map(|v| v.count).unwrap_or(0);
        let unavailable_n = unavailable.as_ref().map(|v| v.count).unwrap_or(0);

        // 본문 파일 줄기(serial) 집합. 긴 serial 은 해시 파일명으로 저장되므로
        // catalog·manifest·unavailable 의 serial 에서 파일명 줄기를 역매핑한다.
        let stem_to_serial: BTreeMap<String, String> = [&catalog, &manifest, &unavailable]
            .into_iter()
            .flatten()
            .flat_map(|v| v.ids.keys())
            .map(|serial| {
                let name = body_file_name(serial);
                let stem = name.strip_suffix(".xml").unwrap_or(&name).to_string();
                (stem, serial.clone())
            })
            .collect();
        let mut body_ids: BTreeMap<String, u64> = BTreeMap::new();
        for p in bf {
            if let Some(stem) = p.file_stem().and_then(|x| x.to_str()) {
                // 해시가 필요한 serial 의 비표준 파일명은 역매핑하지 않는다.
                // raw stem 으로 넣으면 catalog 밖 본문으로 구조 오류가 된다.
                let serial = stem_to_serial.get(stem).cloned().unwrap_or_else(|| {
                    if body_file_name(stem) == format!("{stem}.xml") {
                        stem.to_string()
                    } else {
                        format!("noncanonical:{stem}")
                    }
                });
                *body_ids.entry(serial).or_insert(0) += 1;
            }
        }
        let body_dups: Vec<&String> = body_ids
            .iter()
            .filter(|(_, n)| **n > 1)
            .map(|(k, _)| k)
            .collect();
        if !body_dups.is_empty() {
            structural_errors.push(format!(
                "{name}: 본문 파일 serial 중복 {}건 (예: {})",
                body_dups.len(),
                sample_ids(body_dups.into_iter())
            ));
        }

        let body_set: BTreeSet<&String> = body_ids.keys().collect();
        if let Some(man) = &manifest {
            let man_set: BTreeSet<&String> = man.ids.keys().collect();
            let man_outside: Vec<&String> = man_set.difference(&body_set).copied().collect();
            if !man_outside.is_empty() {
                structural_errors.push(format!(
                    "{name}: 본문 파일이 없는 manifest serial {}건 (예: {})",
                    man_outside.len(),
                    sample_ids(man_outside.into_iter())
                ));
            }
            if manifest_exists {
                let body_untracked: Vec<&String> =
                    body_set.difference(&man_set).copied().collect();
                if !body_untracked.is_empty() {
                    structural_errors.push(format!(
                        "{name}: manifest에 없는 본문 serial {}건 (예: {})",
                        body_untracked.len(),
                        sample_ids(body_untracked.into_iter())
                    ));
                }
            }
        }

        if let (Some(cat), Some(unav)) = (&catalog, &unavailable) {
            let cat_set: BTreeSet<&String> = cat.ids.keys().collect();
            let unav_set: BTreeSet<&String> = unav.ids.keys().collect();
            let overlap: Vec<&String> = body_set.intersection(&unav_set).copied().collect();
            if !overlap.is_empty() {
                structural_errors.push(format!(
                    "{name}: 본문과 unavailable에 모두 있는 serial {}건 (예: {})",
                    overlap.len(),
                    sample_ids(overlap.into_iter())
                ));
            }
            let unav_outside: Vec<&String> = unav_set.difference(&cat_set).copied().collect();
            if !unav_outside.is_empty() {
                structural_errors.push(format!(
                    "{name}: catalog에 없는 unavailable serial {}건 (예: {})",
                    unav_outside.len(),
                    sample_ids(unav_outside.into_iter())
                ));
            }
            let body_outside: Vec<&String> = body_set.difference(&cat_set).copied().collect();
            if !body_outside.is_empty() {
                structural_errors.push(format!(
                    "{name}: catalog에 없는 본문 serial {}건 (예: {})",
                    body_outside.len(),
                    sample_ids(body_outside.into_iter())
                ));
            }
            // licbyl은 list-only라 본문 전건 보유를 요구하지 않는다. 그 밖은 catalog = 본문 ∪ unavailable.
            if name != "licbyl" || !bf.is_empty() {
                let covered: BTreeSet<&String> = body_set.union(&unav_set).copied().collect();
                let missing: Vec<&String> = cat_set.difference(&covered).copied().collect();
                if !missing.is_empty() {
                    structural_errors.push(format!(
                        "{name}: 본문도 unavailable도 없는 catalog serial {}건 (예: {})",
                        missing.len(),
                        sample_ids(missing.into_iter())
                    ));
                }
            }
        }

        let body_missing = if name == "licbyl" || catalog.is_none() || unavailable.is_none() {
            J::Null
        } else {
            let body_diff = catalog_n as i64 - bf.len() as i64 - unavailable_n as i64;
            if body_diff != 0 {
                structural_errors.push(format!(
                    "{name}: catalog({catalog_n}) != body({}) + unavailable({unavailable_n})",
                    bf.len()
                ));
            }
            J::Int(body_diff)
        };
        invalid_total += body.get_int("xml_invalid") + listing.get_int("xml_invalid");
        let mode = if !bf.is_empty() {
            "body"
        } else if !lf.is_empty() {
            "list-only"
        } else {
            structural_errors.push(format!("{name}: XML 파일 없음(no-xml)"));
            "no-xml"
        };
        let catalog_records_json = catalog
            .as_ref()
            .map(|v| J::Int(v.count as i64))
            .unwrap_or(J::Null);
        let manifest_records_json = manifest
            .as_ref()
            .map(|v| J::Int(v.count as i64))
            .unwrap_or(J::Null);
        let unavailable_records_json = unavailable
            .as_ref()
            .map(|v| J::Int(v.count as i64))
            .unwrap_or(J::Null);
        cats.push((
            name.clone(),
            J::obj(vec![
                ("catalog_records", catalog_records_json),
                ("manifest_records", manifest_records_json),
                ("unavailable_records", unavailable_records_json),
                ("body", body),
                ("list", listing),
                ("body_missing_records", body_missing),
                ("mode", J::Str(mode.to_string())),
                (
                    "in_semantic_scope",
                    J::Bool(scoped_categories.contains(name)),
                ),
            ]),
        ));
    }
    let ncat = cats.len();
    if ncat == 0 {
        structural_errors.push("스냅샷 내 유효한 카테고리 디렉터리가 0개입니다".to_string());
    }
    let snap_str = snapshot
        .to_str()
        .ok_or_else(|| (2, format!("UTF-8 이 아닌 경로: {}", snapshot.display())))?
        .to_string();
    let result = J::obj(vec![
        ("snapshot", J::Str(snap_str)),
        ("jobs", J::Int(max_workers as i64)),
        (
            "semantic_scope",
            J::Arr(valid_scope.into_iter().map(J::Str).collect()),
        ),
        (
            "invalid_semantic_scope",
            J::Arr(invalid_scope.into_iter().map(J::Str).collect()),
        ),
        ("category_count", J::Int(ncat as i64)),
        ("invalid_xml_files", J::Int(invalid_total)),
        (
            "structural_error_count",
            J::Int(structural_errors.len() as i64),
        ),
        (
            "structural_errors",
            J::Arr(structural_errors.iter().cloned().map(J::Str).collect()),
        ),
        ("categories", J::Obj(cats)),
    ]);

    let mut text = result.pretty();
    text.push('\n');
    write_atomic(out, &text).map_err(|e| (2, e))?;

    let stdout = std::io::stdout();
    let mut so = stdout.lock();
    let mut writable = true;
    if let J::Obj(cs) = &result.get("categories") {
        for (name, m) in cs {
            if !writable {
                break;
            }
            let body = m.get("body");
            let listing = m.get("list");
            writable = write_line(
                &mut so,
                &format!(
                    "[source-audit] {}: catalog={}, body XML={}/{}, list XML={}/{}, invalid={}",
                    name,
                    match m.get("catalog_records") {
                        J::Null => "null".to_string(),
                        _ => m.get_int("catalog_records").to_string(),
                    },
                    body.get_int("xml_valid"),
                    body.get_int("files"),
                    listing.get_int("xml_valid"),
                    listing.get_int("files"),
                    body.get_int("xml_invalid") + listing.get_int("xml_invalid")
                ),
            );
            for coll in [body, listing] {
                if let J::Arr(errs) = coll.get("error_examples") {
                    for e in errs {
                        if let (J::Str(f), J::Str(er)) = (e.get("file"), e.get("error")) {
                            writable = write_line(
                                &mut so,
                                &format!("[source-audit] XML 오류 {name}/{f}: {er}"),
                            ) && writable;
                        }
                    }
                }
                let omitted = coll.get_int("error_examples_omitted");
                if omitted > 0 {
                    writable = write_line(
                        &mut so,
                        &format!("[source-audit] XML 오류 {name}: 외 {omitted}건 생략"),
                    ) && writable;
                }
            }
            let _ = so.flush();
        }
    }
    for se in &structural_errors {
        if !write_line(&mut so, &format!("[source-audit] 구조 오류: {se}")) {
            writable = false;
            break;
        }
    }
    if writable {
        write_line(
            &mut so,
            &format!(
                "[source-audit] 유형 {ncat}개, 유효하지 않은 XML {invalid_total}개, 구조 오류 {}건",
                structural_errors.len()
            ),
        );
    }
    let _ = so.flush();
    drop(so);
    Ok(if invalid_total != 0 || !structural_errors.is_empty() {
        1
    } else {
        0
    })
}

/// CLI 인자 파싱 실패(종료 1·2) 시에도 지정된 `--out`의 옛 `source_audit.json`을 정리할 수 있도록
/// `--out`·`--snap` 원시 값을 먼저 훑는다 (#13).
fn peek_cli_out_and_snap(args: &[std::ffi::OsString]) -> (Option<PathBuf>, Option<PathBuf>) {
    let mut out = None;
    let mut snap = None;
    let mut i = 0usize;
    while i < args.len() {
        let ab = args[i].as_bytes();
        if let Some(rest) = ab.strip_prefix(b"--out=") {
            if !rest.is_empty() && out.is_none() {
                out = Some(PathBuf::from(std::ffi::OsStr::from_bytes(rest)));
            }
        } else if ab == b"--out" {
            if let Some(next) = args.get(i + 1) {
                if !next.is_empty() && !next.as_bytes().starts_with(b"--") && out.is_none() {
                    out = Some(PathBuf::from(next));
                }
            }
            i += 1;
        } else if let Some(rest) = ab.strip_prefix(b"--snap=") {
            if !rest.is_empty() && snap.is_none() {
                snap = Some(PathBuf::from(std::ffi::OsStr::from_bytes(rest)));
            }
        } else if ab == b"--snap" {
            if let Some(next) = args.get(i + 1) {
                if !next.is_empty() && !next.as_bytes().starts_with(b"--") && snap.is_none() {
                    snap = Some(PathBuf::from(next));
                }
            }
            i += 1;
        }
        i += 1;
    }
    (out, snap)
}

fn main() {
    // 비UTF-8 경로 인자에서 패닉하지 않도록 OsString으로 받는다.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args.first().map(|s| s.as_bytes()) == Some(b"--cache-sig".as_slice()) {
        if args.len() != 1 {
            die("--cache-sig 는 추가 인자를 받지 않습니다");
        }
        println!(
            "{{\"schema\":1,\"bin\":\"klaw-audit\",\"code_sem_hash\":\"{}\"}}",
            env!("KLAW_AUDIT_CODE_SEM_HASH")
        );
        return;
    }
    if matches!(
        args.first().map(|s| s.as_bytes()),
        Some(b"seal-manifest") | Some(b"verify-manifest")
    ) {
        let mode = args[0].as_bytes();
        let mut snap: Option<PathBuf> = None;
        let mut file_arg: Option<PathBuf> = None;
        let mut i = 1usize;
        while i < args.len() {
            let k = args[i].as_bytes();
            if k == b"--snap" && i + 1 < args.len() {
                if snap.is_some() {
                    die("--snap 중복");
                }
                snap = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            } else if (k == b"--out" || k == b"--manifest") && i + 1 < args.len() {
                if file_arg.is_some() {
                    die("--out/--manifest 중복");
                }
                file_arg = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            } else {
                die(&format!("알 수 없는 인자: {}", args[i].to_string_lossy()));
            }
        }
        let snap = snap.unwrap_or_else(|| die("--snap 이 필요합니다"));
        let manifest_path =
            file_arg.unwrap_or_else(|| snap.join(snap_manifest::DEFAULT_MANIFEST_NAME));
        if mode == b"seal-manifest" {
            match snap_manifest::write_snap_manifest(&snap, &manifest_path) {
                Ok(root) => {
                    let m_json = J::Str(manifest_path.display().to_string()).compact();
                    println!("{{\"schema\":1,\"root\":\"{root}\",\"manifest\":{m_json}}}");
                    return;
                }
                Err(e) => {
                    eprintln!("klaw-audit seal-manifest: {e}");
                    std::process::exit(1);
                }
            }
        } else {
            match snap_manifest::verify_snap_manifest(&snap, &manifest_path) {
                Ok((root, count)) => {
                    println!("MANIFEST_OK root={root} count={count}");
                    return;
                }
                Err(e) => {
                    eprintln!("klaw-audit verify-manifest: {e}");
                    std::process::exit(1);
                }
            }
        }
    }
    if args.first().map(|s| s.as_bytes()) == Some(b"scan".as_slice()) {
        let files: Vec<PathBuf> = args[1..].iter().map(PathBuf::from).collect();
        std::process::exit(cmd_scan(&files));
    }
    let (peek_out, peek_snap) = peek_cli_out_and_snap(&args);
    let die_cli = |msg: &str| -> ! {
        if let Some(ref o) = peek_out {
            best_effort_purge_stale_output(o, peek_snap.as_deref());
        }
        die(msg)
    };
    let mut snap: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut jobs: Option<i64> = None;
    let mut scope: Vec<String> = Vec::new();
    let mut prefetch: Option<usize> = None;
    let mut it = args.into_iter().peekable();
    while let Some(a) = it.next() {
        let a_bytes = a.as_bytes().to_vec();
        let (k, inline): (Vec<u8>, Option<std::ffi::OsString>) =
            match a_bytes.iter().position(|&c| c == b'=') {
                Some(pos) if a_bytes.starts_with(b"--") => (
                    a_bytes[..pos].to_vec(),
                    Some(std::ffi::OsString::from_vec(a_bytes[pos + 1..].to_vec())),
                ),
                _ => (a_bytes.clone(), None),
            };
        let k_str = String::from_utf8_lossy(&k).into_owned();
        let val = |it: &mut std::iter::Peekable<std::vec::IntoIter<std::ffi::OsString>>| {
            if let Some(v) = inline.clone() {
                if v.is_empty() {
                    die_cli(&format!("{k_str} 값이 비어 있습니다"));
                }
                return v;
            }
            match it.peek() {
                None => die_cli(&format!("{k_str} 값이 없습니다")),
                Some(next) if next.as_bytes().starts_with(b"--") => {
                    die_cli(&format!("{k_str} 값이 없습니다(다음 옵션 흡수 방지)"))
                }
                Some(_) => it.next().unwrap(),
            }
        };
        let val_str = |v: std::ffi::OsString| -> String {
            v.into_string()
                .unwrap_or_else(|_| die_cli(&format!("{k_str} 값은 UTF-8이어야 합니다")))
        };
        match k.as_slice() {
            b"--snap" => {
                if snap.is_some() {
                    die_cli("--snap 중복");
                }
                snap = Some(PathBuf::from(val(&mut it)));
            }
            b"--out" => {
                if out.is_some() {
                    die_cli("--out 중복");
                }
                out = Some(PathBuf::from(val(&mut it)));
            }
            b"--jobs" => {
                if jobs.is_some() {
                    die_cli("--jobs 중복");
                }
                jobs = Some(
                    val_str(val(&mut it))
                        .trim()
                        .parse()
                        .unwrap_or_else(|_| die_cli("--jobs 는 정수")),
                );
            }
            b"--semantic-scope" => scope.push(val_str(val(&mut it))),
            b"--python" | b"--ksem" => {
                // 옛 호출자 호환용 사문 옵션: 조용히 버리지 않고 값 검증 + 경고를 남긴다.
                let v = val(&mut it);
                if k.as_slice() == b"--ksem" && !Path::new(&v).exists() {
                    die_cli("--ksem 경로가 없습니다");
                }
                eprintln!(
                    "klaw-audit: 경고: {k_str}은(는) 더 이상 쓰이지 않는 옵션이라 무시합니다"
                );
            }
            b"--prefetch" => {
                if prefetch.is_some() {
                    die_cli("--prefetch 중복");
                }
                prefetch = Some(
                    val_str(val(&mut it))
                        .trim()
                        .parse()
                        .unwrap_or_else(|_| die_cli("--prefetch 는 정수")),
                );
            }
            _ => die_cli(&format!("알 수 없는 인자: {}", a.to_string_lossy())),
        }
    }
    let snap = snap.unwrap_or_else(|| die_cli("--snap 이 필요합니다"));
    let out = out.unwrap_or_else(|| die_cli("--out 이 필요합니다"));
    let jobs = jobs.unwrap_or(cpu_count() as i64);
    let prefetch = prefetch.unwrap_or(512);

    let snapshot = match std::fs::canonicalize(&snap) {
        Ok(p) if p.is_dir() => p,
        _ => {
            best_effort_purge_stale_output(&out, Some(&snap));
            eprintln!(
                "FileNotFoundError: 스냅샷 디렉터리가 없습니다: {}",
                snap.display()
            );
            std::process::exit(1);
        }
    };
    if jobs < 1 {
        best_effort_purge_stale_output(&out, Some(&snapshot));
        eprintln!("ValueError: jobs는 1 이상이어야 합니다");
        std::process::exit(1);
    }
    let max_workers = (jobs as usize).min(cpu_count());
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(max_workers)
        .build_global();
    match run_snapshot_audit(&snapshot, &out, max_workers, &scope, prefetch) {
        Ok(code) => std::process::exit(code),
        Err((code, msg)) => {
            eprintln!("klaw-audit: {msg}");
            std::process::exit(code);
        }
    }
}

#[cfg(test)]
#[path = "../../buildsig.rs"]
mod buildsig_audit_test;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_expansion_depth_uses_big_stack_fallback() {
        // #15 NB-4: 엔티티 확장 깊이는 태그 측정으로 안 보인다. 확장 깊이를 재어
        // 큰 스택 폴백을 타야 하며, 그렇지 않으면 roxmltree 재귀가 중단된다.
        let deep = "<d>".repeat(30_000) + &"</d>".repeat(30_000);
        let xml = format!(
            "<?xml version=\"1.0\"?><!DOCTYPE 법령 [<!ENTITY e \"{deep}\">]><법령>&e;</법령>"
        );
        let res = audit_xml_bytes(xml.as_bytes());
        assert!(res.error.is_empty(), "{}", res.error);
        assert!(res.elements >= 30_000, "elements={}", res.elements);
        // 양성 대조: 얕은 엔티티 확장도 종전처럼 센다.
        let xml = "<?xml version=\"1.0\"?><!DOCTYPE 법령 [<!ENTITY e \"<d>x</d>\">]><법령>&e;</법령>";
        let res = audit_xml_bytes(xml.as_bytes());
        assert!(res.error.is_empty(), "{}", res.error);
        assert_eq!(res.elements, 2);
    }

    #[test]
    fn fallback_accepts_valid_pi_doctype_namespace_and_rejects_broken_xml() {
        // 1) PI + DOCTYPE + namespace 가 있는 적법한 XML 은 Defer 되더라도 표준 파서 폴백으로 Valid 판정되어야 한다 (#497).
        let valid_pi_ns = r#"<?xml version="1.0" encoding="UTF-8"?>
<?xml-stylesheet type="text/xsl" href="law.xsl"?>
<!DOCTYPE 법령>
<ns:법령 xmlns:ns="https://law.go.kr/ns">
  <ns:기본정보><ns:법령명>시험법</ns:법령명></ns:기본정보>
</ns:법령>"#
            .as_bytes();
        assert!(matches!(
            scan::scan_bytes(valid_pi_ns),
            scan::Verdict::Defer(_)
        ));
        let r = audit_xml_bytes(valid_pi_ns);
        assert!(r.error.is_empty(), "유효 XML 이 실패 처리됨: {:?}", r);
        assert_eq!(r.root, "{https://law.go.kr/ns}법령");
        assert_eq!(r.elements, 3);
        assert_eq!(r.chars, 3);

        // 2) 일반 부분집합 XML 과 폴백 집계(elements, chars) 동치 확인
        let simple = "<법령><조문>제1조<!--주석--> 본문</조문></법령>".as_bytes();
        let fast = audit_xml_bytes(simple);
        let with_pi = "<?mso-application progid=\"Word.Document\"?><법령><조문>제1조<!--주석--> 본문</조문></법령>".as_bytes();
        let fb = audit_xml_bytes(with_pi);
        assert!(fast.error.is_empty() && fb.error.is_empty());
        assert_eq!(
            (fast.root, fast.elements, fast.chars),
            (fb.root, fb.elements, fb.chars)
        );

        // 3) 실제 손상된 XML(닫는 태그 불일치·비허용 C0 제어문자)은 xml-invalid 를 반환해야 한다.
        let broken_tag = "<?pi x?><법령><조문>본문</법령>".as_bytes();
        let r_broken = audit_xml_bytes(broken_tag);
        assert!(r_broken.error.starts_with("xml-invalid:"), "{r_broken:?}");

        let bad_c0 = b"<doc>a\x02b</doc>";
        let r_c0 = audit_xml_bytes(bad_c0);
        assert!(r_c0.error.starts_with("xml-invalid:"), "{r_c0:?}");

        // 4) UTF-16 BOM(LE) + 한글 PI 문서도 재할당 없이 정확히 디코딩·집계되어야 한다.
        let mut utf16_le = vec![0xFFu8, 0xFEu8];
        for u in "<?pi x?><법령><조문>한글 본문</조문></법령>".encode_utf16() {
            utf16_le.extend_from_slice(&u.to_le_bytes());
        }
        let r_u16 = audit_xml_bytes(&utf16_le);
        assert!(r_u16.error.is_empty(), "{r_u16:?}");
        assert_eq!(
            (r_u16.root.as_str(), r_u16.elements, r_u16.chars),
            ("법령", 2, 5)
        );
    }

    #[test]
    fn rejects_encoding_mismatches_and_strict_xml_1_0_namespace_violations() {
        let mut u16le_utf8_decl = vec![0xFFu8, 0xFEu8];
        for u in "<?xml version=\"1.0\" encoding=\"UTF-8\"?><법령/>".encode_utf16() {
            u16le_utf8_decl.extend_from_slice(&u.to_le_bytes());
        }
        assert!(!audit_xml_bytes(&u16le_utf8_decl).error.is_empty());

        let mut utf8_bom_u16_decl = vec![0xEFu8, 0xBBu8, 0xBFu8];
        utf8_bom_u16_decl.extend_from_slice(b"<?xml version=\"1.0\" encoding=\"UTF-16\"?><a/>");
        assert!(!audit_xml_bytes(&utf8_bom_u16_decl).error.is_empty());

        assert!(
            !audit_xml_bytes(b"<?xml version=\"1.0\" encoding=\"UTF-16\"?><a/>")
                .error
                .is_empty()
        );
        assert!(
            !audit_xml_bytes(b"<?xml version=\"1.0\" encoding=\"euc-kr\"?><a/>")
                .error
                .is_empty()
        );
        assert!(!audit_xml_bytes(
            "<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?><법령/>".as_bytes()
        )
        .error
        .is_empty());

        let mut double_bom = vec![0xEFu8, 0xBBu8, 0xBFu8, 0xEFu8, 0xBBu8, 0xBFu8];
        double_bom.extend_from_slice(b"<a/>");
        assert!(!audit_xml_bytes(&double_bom).error.is_empty(), "double BOM");

        for bad in [
            "<?xml version=\"1.0 \"?><a/>",
            "<?xml version=\"1.0\" standalone=\"YES\"?><a/>",
            "<?XML v?><a/>",
            "<a xmlns=\"http://a\" xmlns=\"http://b\"/>",
            "<p:a xmlns:p=\"http://a\"><b xmlns:p=\"\"/></p:a>",
            "<a xmlns:xmlns=\"http://a\"/>",
            "<:a/>",
            "<a :b=\"1\"/>",
            "<\u{FEFF}a/>",
            "<a \u{FEFF}b=\"1\"/>",
        ] {
            let res = audit_xml_bytes(bad.as_bytes());
            assert!(
                !res.error.is_empty(),
                "유효하지 않은 XML 이 통과함: {bad} -> {res:?}"
            );
        }
    }

    #[test]
    fn snapshot_audit_and_scan_reject_empty_broken_symlinks_and_corrupt_catalogs() {
        use std::ffi::OsStr;
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("klaw_audit_608_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let out_dir = base.join("out");

        assert_ne!(cmd_scan(&[]), 0);
        assert_ne!(cmd_scan(&[base.join("missing.xml")]), 0);
        assert_ne!(cmd_scan(std::slice::from_ref(&base)), 0);

        let empty_snap = base.join("empty_snap");
        std::fs::create_dir_all(&empty_snap).unwrap();
        assert_eq!(run_snapshot_audit(&empty_snap, &out_dir, 1, &[], 64), Ok(1));

        let man_only = base.join("man_only");
        std::fs::create_dir_all(man_only.join("law")).unwrap();
        std::fs::write(man_only.join("law/manifest.jsonl"), "{\"id\":\"1\"}\n").unwrap();
        assert_eq!(run_snapshot_audit(&man_only, &out_dir, 1, &[], 64), Ok(1));

        assert!(matches!(
            run_snapshot_audit(&man_only.join("law"), &out_dir, 1, &[], 64),
            Err((1, _))
        ));

        let snap = base.join("valid_snap");
        std::fs::create_dir_all(snap.join("law/body")).unwrap();
        std::fs::create_dir_all(snap.join("law/list")).unwrap();
        std::fs::write(snap.join("law/catalog.jsonl"), "{\"id\":\"1\"}\n").unwrap();
        std::fs::write(
            snap.join("law/body/1.xml"),
            "<법령><조문>본문</조문></법령>",
        )
        .unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(0));

        symlink(
            snap.join("law/body/nonexistent.xml"),
            snap.join("law/body/gone.xml"),
        )
        .unwrap();
        std::fs::write(
            snap.join("law/catalog.jsonl"),
            "{\"id\":\"1\"}\n{\"id\":\"2\"}\n",
        )
        .unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));
        std::fs::remove_file(snap.join("law/body/gone.xml")).unwrap();

        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));
        std::fs::write(snap.join("law/catalog.jsonl"), "").unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));

        std::fs::write(snap.join("law/catalog.jsonl"), "{\"id\":\"1\"}\n\n").unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));
        std::fs::write(snap.join("law/catalog.jsonl"), "not-json\n").unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));

        // list-only 모드라도 0바이트 catalog.jsonl 은 구조 오류(exit 1)여야 함 (#608)
        let list_empty_cat = base.join("list_empty_cat");
        std::fs::create_dir_all(list_empty_cat.join("licbyl/list")).unwrap();
        std::fs::write(list_empty_cat.join("licbyl/catalog.jsonl"), "").unwrap();
        std::fs::write(
            list_empty_cat.join("licbyl/list/page_0001.xml"),
            "<LawSearch><totalCnt>1</totalCnt></LawSearch>",
        )
        .unwrap();
        assert_eq!(
            run_snapshot_audit(&list_empty_cat, &out_dir, 1, &[], 64),
            Ok(1)
        );

        // 깊은 중첩 JSON 객체도 스택 오버플로 없이 유효로 읽혀야 함 (#748)
        let deep = format!("{}\"v\"{}", "{\"a\":".repeat(1000), "}".repeat(1000));
        assert!(json::is_valid_json_object_line(&deep));
        assert!(!json::is_valid_json_object_line("{\"a\":1,\"a\":2}"));
        assert!(!json::is_valid_json_object_line("{\"a\":\"\\ud800\"}"));

        // body 가 일반 파일인 경우 거부
        let file_body = base.join("file_body_snap");
        std::fs::create_dir_all(file_body.join("law")).unwrap();
        std::fs::write(file_body.join("law/catalog.jsonl"), "{\"id\":\"1\"}\n").unwrap();
        std::fs::write(file_body.join("law/body"), "not-a-dir").unwrap();
        assert_eq!(run_snapshot_audit(&file_body, &out_dir, 1, &[], 64), Ok(1));

        let non_utf8_snap = base.join("non_utf8");
        std::fs::create_dir_all(&non_utf8_snap).unwrap();
        let bad_cat = non_utf8_snap.join(OsStr::from_bytes(b"cat_\x80"));
        if std::fs::create_dir_all(&bad_cat).is_ok() {
            assert!(matches!(
                run_snapshot_audit(&non_utf8_snap, &out_dir, 1, &[], 64),
                Err((2, _))
            ));
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn issue_748_boundaries() {
        use std::ffi::OsStr;
        use std::os::unix::fs::symlink;

        // XML 1.1·인코딩 별칭·BOM 없는 UTF-16(PI 있어 폴백 경로)·깊은 중첩·부분 집계
        assert!(audit_xml_bytes(b"<?xml version=\"1.1\"?><a/>")
            .error
            .is_empty());
        assert!(
            audit_xml_bytes(b"<?xml version=\"1.0\" encoding=\"utf8\"?><a/>")
                .error
                .is_empty()
        );
        let mut u16_no_bom = Vec::new();
        for u in "<?pi x?><법령><조문>본문</조문></법령>".encode_utf16() {
            u16_no_bom.extend_from_slice(&u.to_le_bytes());
        }
        let r = audit_xml_bytes(&u16_no_bom);
        assert!(r.error.is_empty(), "{r:?}");
        let deep = format!("{}x{}", "<a>".repeat(3000), "</a>".repeat(3000));
        let r = audit_xml_bytes(format!("<?pi x?>{deep}").as_bytes());
        assert!(r.error.is_empty() && r.elements == 3000, "{r:?}");
        let r = audit_xml_bytes(b"<a><b>x</b>tail<c>y</a>");
        assert!(
            !r.error.is_empty() && r.elements >= 1 && r.chars >= 6,
            "{r:?}"
        );

        let base = std::env::temp_dir().join(format!("klaw_audit_748_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let out_dir = base.join("out");
        let mk = |snap: &Path, cat: &str, catalog: &str, bodies: &[&str]| {
            std::fs::create_dir_all(snap.join(cat).join("body")).unwrap();
            std::fs::create_dir_all(snap.join(cat).join("list")).unwrap();
            std::fs::write(snap.join(cat).join("catalog.jsonl"), catalog).unwrap();
            for b in bodies {
                std::fs::write(snap.join(cat).join("body").join(b), "<법령/>").unwrap();
            }
        };

        // 개수만 맞고 serial이 다르면 구조 오류
        let snap = base.join("id_mismatch");
        mk(&snap, "law", "{\"serial\":\"1\"}\n", &["2.xml"]);
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));
        // 중복 serial·빈 객체
        let snap = base.join("dup");
        mk(
            &snap,
            "law",
            "{\"serial\":\"1\"}\n{\"serial\":\"1\"}\n",
            &["1.xml"],
        );
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));
        let snap = base.join("empty_rec");
        mk(&snap, "law", "{}\n", &["1.xml"]);
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));
        // unavailable이 본문과 겹침 / catalog 밖
        let snap = base.join("unav_overlap");
        mk(&snap, "law", "{\"serial\":\"1\"}\n", &["1.xml"]);
        std::fs::write(snap.join("law/unavailable.jsonl"), "{\"serial\":\"1\"}\n").unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));
        // manifest serial에 본문 없음
        let snap = base.join("man_outside");
        mk(&snap, "law", "{\"serial\":\"1\"}\n", &["1.xml"]);
        std::fs::write(snap.join("law/manifest.jsonl"), "{\"serial\":\"9\"}\n").unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));
        // licbyl: 본문 폴더 없어도 되고, unavailable은 catalog 안이어야 함
        let snap = base.join("licbyl_ok");
        std::fs::create_dir_all(snap.join("licbyl/list")).unwrap();
        std::fs::write(snap.join("licbyl/catalog.jsonl"), "{\"serial\":\"1\"}\n").unwrap();
        std::fs::write(snap.join("licbyl/list/page.xml"), "<LawSearch/>").unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(0));
        std::fs::write(
            snap.join("licbyl/unavailable.jsonl"),
            "{\"serial\":\"9\"}\n",
        )
        .unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));

        // body라는 이름의 카테고리 허용, 숨김·루트 파일은 구조 오류
        let snap = base.join("cat_named_body");
        mk(&snap, "body", "{\"serial\":\"1\"}\n", &["1.xml"]);
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(0));
        std::fs::write(snap.join("stray.txt"), "x").unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));
        std::fs::remove_file(snap.join("stray.txt")).unwrap();
        std::fs::create_dir_all(snap.join(".hidden")).unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));

        // 같은 디렉터리를 가리키는 카테고리 링크는 이중 계수하지 않고, 이름순과 무관하게 실제 디렉터리를 유지함
        let snap = base.join("dup_cat");
        mk(&snap, "law", "{\"serial\":\"1\"}\n", &["1.xml"]);
        symlink(snap.join("law"), snap.join("a_law_alias")).unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));
        let dup_text = std::fs::read_to_string(out_dir.join("source_audit.json")).unwrap();
        assert!(dup_text.contains("\"law\":"), "{dup_text}");
        assert!(!dup_text.contains("\"a_law_alias\":"), "{dup_text}");

        // FIFO인 .xml은 멈추지 않고 구조 오류
        let snap = base.join("fifo");
        mk(&snap, "law", "{\"serial\":\"1\"}\n", &["1.xml"]);
        let fifo = snap.join("law/body/2.xml");
        let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o644) }, 0);
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 512), Ok(1));

        // 비UTF-8 하위 디렉터리 안 XML도 수집
        let snap = base.join("nonutf8_sub");
        mk(
            &snap,
            "law",
            "{\"serial\":\"1\"}\n{\"serial\":\"2\"}\n",
            &["1.xml"],
        );
        let sub = snap.join("law/body").join(OsStr::from_bytes(b"sub_\x80"));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("2.xml"), "<법령/>").unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(0));

        // 의미 범위 검증
        let snap = base.join("scope");
        mk(&snap, "law", "{\"serial\":\"1\"}\n", &["1.xml"]);
        assert_eq!(
            run_snapshot_audit(&snap, &out_dir, 1, &["law".to_string()], 64),
            Ok(0)
        );
        assert_eq!(
            run_snapshot_audit(&snap, &out_dir, 1, &["ordin".to_string()], 64),
            Ok(1)
        );
        assert_eq!(
            run_snapshot_audit(&snap, &out_dir, 1, &["law".into(), "law".into()], 64),
            Ok(1)
        );

        // 출력 디렉터리가 스냅샷 안에 있어도 두 번 실행 결과가 같음
        let snap = base.join("out_inside");
        mk(&snap, "law", "{\"serial\":\"1\"}\n", &["1.xml"]);
        let inside = snap.join("audit-out");
        assert_eq!(run_snapshot_audit(&snap, &inside, 1, &[], 64), Ok(0));
        assert_eq!(run_snapshot_audit(&snap, &inside, 1, &[], 64), Ok(0));

        std::fs::remove_dir_all(&inside).unwrap();
        // 미리 심은 임시 파일 링크 대상을 절삭하지 않음
        let victim = base.join("victim.txt");
        std::fs::write(&victim, "keep").unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();
        let _ = std::fs::remove_file(out_dir.join("source_audit.json.tmp"));
        symlink(&victim, out_dir.join("source_audit.json.tmp")).unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(0));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");

        // 오류 예시 생략 건수와 상대 경로
        let snap = base.join("many_errors");
        std::fs::create_dir_all(snap.join("law/body/sub")).unwrap();
        std::fs::create_dir_all(snap.join("law/list")).unwrap();
        let mut catalog = String::new();
        for i in 0..25 {
            catalog.push_str(&format!("{{\"serial\":\"{i}\"}}\n"));
            std::fs::write(snap.join(format!("law/body/sub/{i}.xml")), "<법령>").unwrap();
        }
        std::fs::write(snap.join("law/catalog.jsonl"), catalog).unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));
        let text = std::fs::read_to_string(out_dir.join("source_audit.json")).unwrap();
        assert!(text.contains("\"error_examples_omitted\": 5"), "{text}");
        assert!(text.contains("body/sub/"), "{text}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn record_id_handles_multibyte_strings_and_surrogate_bounds() {
        let long_title = "법령본문".repeat(4000);
        let line = format!(r#"{{"title":"{long_title}","serial":"한글-\ud83d\ude00-01"}}"#);
        assert_eq!(record_id(&line).as_deref(), Some("한글-😀-01"));

        let bad_low = r#"{"serial":"\ud800\u0041"}"#;
        assert_eq!(record_id(bad_low), None);
        let lone_low = r#"{"serial":"\udc00"}"#;
        assert_eq!(record_id(lone_low), None);
    }

    #[test]
    fn issue_10_audit_json_encoding_symlink_and_serial_boundaries() {
        use std::os::unix::fs::symlink;

        // 1) 인코딩 별칭 경계: u-t-f-8, utf_16 거부(음성); US-ASCII, ISO-8859-1 유효 문서 수용(양성)
        assert!(
            !audit_xml_bytes(b"<?xml version=\"1.0\" encoding=\"u-t-f-8\"?><a/>")
                .error
                .is_empty()
        );
        let mut u16_bad = vec![0xFF, 0xFE];
        for u in "<?xml version=\"1.0\" encoding=\"utf_16\"?><a/>".encode_utf16() {
            u16_bad.extend_from_slice(&u.to_le_bytes());
        }
        assert!(!audit_xml_bytes(&u16_bad).error.is_empty());
        assert!(
            audit_xml_bytes(b"<?xml version=\"1.0\" encoding=\"US-ASCII\"?><a>ok</a>")
                .error
                .is_empty()
        );
        assert!(
            !audit_xml_bytes(b"<?xml version=\"1.0\" encoding=\"US-ASCII\"?><a>\x80</a>")
                .error
                .is_empty()
        );
        let latin1 = b"<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?><a>caf\xe9</a>";
        let latin1_res = audit_xml_bytes(latin1);
        assert!(
            latin1_res.error.is_empty() && latin1_res.chars == 4,
            "{latin1_res:?}"
        );

        // 2) record_id: 비문자열·빈 문자열 serial 은 id 로 침묵 대체하지 않음
        assert_eq!(record_id(r#"{"serial":123,"id":"fallback"}"#), None);
        assert_eq!(record_id(r#"{"serial":"","id":"fallback"}"#), None);
        assert_eq!(record_id(r#"{"id":"only-id"}"#).as_deref(), Some("only-id"));

        // 3) 스냅샷 감사: --out == --snap 거부, BOM·공백 선택 JSONL 수용, 심볼릭 링크 이중 계수 차단,
        //    손상 catalog 시 catalog_records: null 및 structural_errors 기록 확인
        let base = std::env::temp_dir().join(format!("klaw_audit_10_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let snap = base.join("snap");
        std::fs::create_dir_all(snap.join("law/body")).unwrap();
        std::fs::create_dir_all(snap.join("law/list")).unwrap();
        std::fs::write(
            snap.join("law/catalog.jsonl"),
            "\u{feff}{\"serial\":\"1\"}\n",
        )
        .unwrap();
        std::fs::write(snap.join("law/unavailable.jsonl"), "   \n\n").unwrap();
        std::fs::write(snap.join("law/body/1.xml"), "<법령/>").unwrap();
        assert!(matches!(
            run_snapshot_audit(&snap, &snap, 1, &[], 64),
            Err((2, _))
        ));

        let out_dir = base.join("out");
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(0));

        // 같은 실제 파일을 가리키는 심볼릭 링크 XML 및 디렉터리 심볼릭 링크 이중 계수 차단
        symlink(snap.join("law/body/1.xml"), snap.join("law/body/alias.xml")).unwrap();
        std::fs::remove_dir_all(snap.join("law/list")).unwrap();
        symlink(snap.join("law/body"), snap.join("law/list")).unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));
        let audit_txt = std::fs::read_to_string(out_dir.join("source_audit.json")).unwrap();
        assert!(
            audit_txt.contains("\"structural_errors\": [") && audit_txt.contains("\"files\": 1"),
            "{audit_txt}"
        );

        // 손상 catalog.jsonl 은 0건이 아닌 null 로 기록되어야 함
        std::fs::remove_file(snap.join("law/body/alias.xml")).unwrap();
        std::fs::remove_file(snap.join("law/list")).unwrap();
        std::fs::create_dir_all(snap.join("law/list")).unwrap();
        std::fs::write(snap.join("law/catalog.jsonl"), "corrupt-line\n").unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out_dir, 1, &[], 64), Ok(1));
        let corrupt_txt = std::fs::read_to_string(out_dir.join("source_audit.json")).unwrap();
        assert!(
            corrupt_txt.contains("\"catalog_records\": null")
                && corrupt_txt.contains("\"structural_error_count\": 1"),
            "{corrupt_txt}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn issue_10_global_symlink_dedup_and_manifest_serial_controls() {
        let base = std::env::temp_dir().join(format!(
            "klaw_audit_issue10_extra_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let snap = base.join("snap");
        let snap_link = base.join("snap_link");
        let out = base.join("out");
        std::fs::create_dir_all(snap.join("law/body")).unwrap();
        std::fs::create_dir_all(snap.join("law/list")).unwrap();
        std::fs::write(snap.join("law/body/1.xml"), b"<a>ok</a>").unwrap();
        std::os::unix::fs::symlink(snap.join("law/body/1.xml"), snap.join("law/list/1.xml")).unwrap();
        std::os::unix::fs::symlink(&snap, &snap_link).unwrap();
        std::os::unix::fs::symlink(&snap, snap.join("loop_cat")).unwrap();
        std::fs::write(snap.join("law/manifest.jsonl"), b"{broken json").unwrap();

        let code = run_snapshot_audit(&snap_link, &out, 1, &[], 64);
        assert_eq!(code, Ok(1));
        let report = std::fs::read_to_string(out.join("source_audit.json")).unwrap();
        assert!(report.contains("중복 대상을 가리키는 심볼릭 링크 XML 제외"), "{report}");
        assert!(report.contains("스냅샷 자신·조상을 가리킴"), "{report}");
        assert!(report.contains("\"manifest_records\": null") || report.contains("\"manifest_records\":null"), "{report}");

        assert_eq!(record_id(r#"{"serial": null, "id": "fallback"}"#), None);
        assert_eq!(record_id(r#"{"serial": {}, "id": "fallback"}"#), None);
        assert_eq!(record_id(r#"{"serial": [], "id": "fallback"}"#), None);

        let _ = std::fs::remove_dir_all(&base);
    }
    #[test]
    fn issue_10_cross_category_symlink_order_and_out_alias_controls() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!(
            "klaw_audit_issue10_order_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let snap = base.join("snap");
        let out = base.join("out");
        // aaa (symlink, collected first) -> zzz (real file, collected later):
        // the real file must be counted once, the symlink excluded.
        std::fs::create_dir_all(snap.join("aaa/body")).unwrap();
        std::fs::create_dir_all(snap.join("aaa/list")).unwrap();
        std::fs::create_dir_all(snap.join("zzz/body")).unwrap();
        std::fs::create_dir_all(snap.join("zzz/list")).unwrap();
        std::fs::write(snap.join("zzz/body/1.xml"), b"<a>ok</a>").unwrap();
        symlink(snap.join("zzz/body/1.xml"), snap.join("aaa/body/1.xml")).unwrap();
        std::fs::write(snap.join("aaa/catalog.jsonl"), b"{\"serial\":\"1\"}\n").unwrap();
        std::fs::write(snap.join("zzz/catalog.jsonl"), b"{\"serial\":\"1\"}\n").unwrap();
        // Subdirectory symlink must be an explicit structural error, not silent.
        symlink(snap.join("zzz/body"), snap.join("aaa/list/sub_link")).unwrap();

        assert_eq!(run_snapshot_audit(&snap, &out, 1, &[], 64), Ok(1));
        let report = std::fs::read_to_string(out.join("source_audit.json")).unwrap();
        assert!(
            report.contains("중복 대상을 가리키는 심볼릭 링크 XML 제외"),
            "{report}"
        );
        assert!(report.contains("하위 디렉터리 심볼릭 링크"), "{report}");
        // File counts: aaa body 0 (symlink excluded), zzz body 1 (real file).
        assert!(report.contains("\"aaa\":"), "{report}");
        let aaa_pos = report.find("\"aaa\"").unwrap();
        let zzz_pos = report.find("\"zzz\"").unwrap();
        assert!(
            report[aaa_pos..zzz_pos].contains("\"files\": 0"),
            "{report}"
        );
        assert!(report[zzz_pos..].contains("\"files\": 1"), "{report}");

        // --snap via symlink alias with --out at the real snapshot root is refused.
        let snap_link = base.join("snap_link");
        symlink(&snap, &snap_link).unwrap();
        assert!(matches!(
            run_snapshot_audit(&snap_link, &snap, 1, &[], 64),
            Err((2, _))
        ));

        // Directory symlink to another category's subdirectory (`aaa/body -> ../zzz/body/sub`) must NOT double-count.
        let sub_snap = base.join("sub_dir_link_snap");
        let sub_out = base.join("sub_dir_link_out");
        std::fs::create_dir_all(sub_snap.join("aaa/list")).unwrap();
        std::fs::create_dir_all(sub_snap.join("zzz/body/sub")).unwrap();
        std::fs::create_dir_all(sub_snap.join("zzz/list")).unwrap();
        std::fs::write(sub_snap.join("zzz/body/sub/1.xml"), b"<a>ok</a>").unwrap();
        symlink(sub_snap.join("zzz/body/sub"), sub_snap.join("aaa/body")).unwrap();
        std::fs::write(sub_snap.join("aaa/catalog.jsonl"), b"{\"serial\":\"1\"}\n").unwrap();
        std::fs::write(sub_snap.join("zzz/catalog.jsonl"), b"{\"serial\":\"1\"}\n").unwrap();
        assert_eq!(run_snapshot_audit(&sub_snap, &sub_out, 1, &[], 64), Ok(1));
        let sub_rep = std::fs::read_to_string(sub_out.join("source_audit.json")).unwrap();
        let a_i = sub_rep.find("\"aaa\"").unwrap();
        let z_i = sub_rep.find("\"zzz\"").unwrap();
        assert!(sub_rep[a_i..z_i].contains("\"files\": 0"), "{sub_rep}");
        assert!(sub_rep[z_i..].contains("\"files\": 1"), "{sub_rep}");

        // Nonexistent --out under a symlink alias of --snap: direct child stays excluded on repeat runs, nested/category path is rejected.
        let clean_snap = base.join("clean_alias_snap");
        let clean_link = base.join("clean_alias_link");
        std::fs::create_dir_all(clean_snap.join("law/body")).unwrap();
        std::fs::create_dir_all(clean_snap.join("law/list")).unwrap();
        std::fs::write(clean_snap.join("law/body/1.xml"), b"<a>ok</a>").unwrap();
        std::fs::write(clean_snap.join("law/catalog.jsonl"), b"{\"serial\":\"1\"}\n").unwrap();
        symlink(&clean_snap, &clean_link).unwrap();
        let alias_out = clean_link.join("audit-out");
        assert_eq!(run_snapshot_audit(&clean_snap, &alias_out, 1, &[], 64), Ok(0));
        assert_eq!(run_snapshot_audit(&clean_snap, &alias_out, 1, &[], 64), Ok(0));
        assert!(matches!(
            run_snapshot_audit(&clean_snap, &clean_link.join("nested/audit-out"), 1, &[], 64),
            Err((2, _))
        ));
        assert!(matches!(
            run_snapshot_audit(&clean_snap, &clean_link.join("law"), 1, &[], 64),
            Err((2, _))
        ));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn issue_13_semantic_scope_stale_output_manifest_scan_and_deep_ns_controls() {
        use std::ffi::OsStr;

        let base = std::env::temp_dir().join(format!(
            "klaw_audit_issue13_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();

        let snap = base.join("snap");
        let out = base.join("out");
        for cat in ["law", "admrul", "licbyl"] {
            std::fs::create_dir_all(snap.join(cat).join("list")).unwrap();
            std::fs::write(
                snap.join(cat).join("catalog.jsonl"),
                "{\"serial\":\"1\"}\n{\"serial\":\"2\"}\n",
            )
            .unwrap();
            std::fs::write(
                snap.join(cat).join("list/page_00001.xml"),
                "<LawSearch><totalCnt>2</totalCnt></LawSearch>",
            )
            .unwrap();
            if cat != "licbyl" {
                std::fs::create_dir_all(snap.join(cat).join("body")).unwrap();
                std::fs::write(snap.join(cat).join("body/1.xml"), "<법령>갑</법령>").unwrap();
                std::fs::write(snap.join(cat).join("body/2.xml"), "<법령>을</법령>").unwrap();
            }
        }

        // 1) 2.1 양성 대조: 적법한 부분집합 semantic_scope("law+admrul")는 전체 카테고리를 물리 감사하되
        //    semantic_scope에 검증된 값만 기록하고 카테고리별 in_semantic_scope 표지를 남긴다.
        let valid_scopes = vec!["law+admrul".to_string()];
        assert_eq!(run_snapshot_audit(&snap, &out, 1, &valid_scopes, 64), Ok(0));
        let ok_json = std::fs::read_to_string(out.join("source_audit.json")).unwrap();
        assert!(
            ok_json.contains("\"semantic_scope\": [\n    \"law+admrul\"\n  ]"),
            "{ok_json}"
        );
        assert!(
            ok_json.contains("\"invalid_semantic_scope\": []"),
            "{ok_json}"
        );
        let licbyl_pos = ok_json.find("\"licbyl\"").unwrap();
        let law_pos = ok_json.find("\"law\"").unwrap();
        assert!(
            ok_json[law_pos..licbyl_pos].contains("\"in_semantic_scope\": true"),
            "{ok_json}"
        );
        assert!(
            ok_json[licbyl_pos..].contains("\"in_semantic_scope\": false"),
            "{ok_json}"
        );

        // 2) 2.1 음성 대조: 잘못된 semantic_scope(없는 카테고리, 빈 값, 공백, 빈 `+` 조각, 내부 중복,
        //    순서만 바꾼 중복 조합)는 structural_errors를 내고 `semantic_scope`에는 절대 남지 않으며
        //    `invalid_semantic_scope`에만 분리 기록된다.
        let mixed_scopes = vec![
            "law+admrul".to_string(),
            "missing_cat".to_string(),
            "   ".to_string(),
            " law".to_string(),
            "law+".to_string(),
            "law+law".to_string(),
            "admrul+law".to_string(),
        ];
        assert_eq!(run_snapshot_audit(&snap, &out, 1, &mixed_scopes, 64), Ok(1));
        let bad_scope_json = std::fs::read_to_string(out.join("source_audit.json")).unwrap();
        let sem_start = bad_scope_json.find("\"semantic_scope\":").unwrap();
        let inv_start = bad_scope_json.find("\"invalid_semantic_scope\":").unwrap();
        let cat_cnt_start = bad_scope_json.find("\"category_count\":").unwrap();
        let sem_slice = &bad_scope_json[sem_start..inv_start];
        let inv_slice = &bad_scope_json[inv_start..cat_cnt_start];
        assert!(sem_slice.contains("\"law+admrul\""), "{sem_slice}");
        for rejected in ["missing_cat", "law+", "law+law", "admrul+law", " law", "   "] {
            let quoted = format!("\"{rejected}\"");
            assert!(
                !sem_slice.contains(&quoted),
                "오염된 semantic_scope: {sem_slice}"
            );
            assert!(
                inv_slice.contains(&quoted),
                "누락된 invalid_semantic_scope: {inv_slice}"
            );
        }

        // 3) 2.2 양성·음성 대조: 정상 실행으로 source_audit.json이 있는 상태에서 종료 코드 2(비UTF-8 카테고리명)나
        //    종료 코드 1(카테고리 디렉터리를 --snap으로 지정)로 실패하면 옛 source_audit.json이 즉시 제거된다.
        //    반면 --out == --snap 충돌 거부 시에는 스냅샷 안 파일을 건드리지 않는다.
        assert_eq!(run_snapshot_audit(&snap, &out, 1, &[], 64), Ok(0));
        assert!(out.join("source_audit.json").exists());

        let non_utf8_snap = base.join("non_utf8_snap");
        std::fs::create_dir_all(&non_utf8_snap).unwrap();
        let bad_dir = non_utf8_snap.join(OsStr::from_bytes(b"cat_\xff"));
        if std::fs::create_dir_all(&bad_dir).is_ok() {
            assert!(matches!(
                run_snapshot_audit(&non_utf8_snap, &out, 1, &[], 64),
                Err((2, _))
            ));
            assert!(
                !out.join("source_audit.json").exists(),
                "종료 코드 2 실패 후 옛 source_audit.json이 잔류함"
            );
        }

        assert_eq!(run_snapshot_audit(&snap, &out, 1, &[], 64), Ok(0));
        assert!(out.join("source_audit.json").exists());
        assert!(matches!(
            run_snapshot_audit(&snap.join("law"), &out, 1, &[], 64),
            Err((1, _))
        ));
        assert!(
            !out.join("source_audit.json").exists(),
            "카테고리 디렉터리 오지정 실패 후 옛 source_audit.json이 잔류함"
        );

        assert_eq!(run_snapshot_audit(&snap, &out, 1, &[], 64), Ok(0));
        assert!(out.join("source_audit.json").exists());
        best_effort_purge_stale_output(&out, Some(&base.join("missing_snap")));
        assert!(
            !out.join("source_audit.json").exists(),
            "CLI 조기 종료 정리 경로에서 옛 source_audit.json이 잔류함"
        );

        let sentinel_in_snap = snap.join("source_audit.json");
        std::fs::write(&sentinel_in_snap, "do-not-touch").unwrap();
        assert!(matches!(
            run_snapshot_audit(&snap, &snap, 1, &[], 64),
            Err((2, _))
        ));
        assert_eq!(
            std::fs::read_to_string(&sentinel_in_snap).unwrap(),
            "do-not-touch"
        );
        std::fs::remove_file(&sentinel_in_snap).unwrap();

        // 4) 2.3 (1) manifest == body 양방향 대조: manifest.jsonl이 존재할 때 본문 serial 일부가 빠지면(음성) 구조 오류,
        //    전건 일치하면(양성) 통과.
        std::fs::write(snap.join("law/manifest.jsonl"), "{\"serial\":\"1\"}\n").unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out, 1, &[], 64), Ok(1));
        let partial_man = std::fs::read_to_string(out.join("source_audit.json")).unwrap();
        assert!(
            partial_man.contains("law: manifest에 없는 본문 serial 1건 (예: 2)"),
            "{partial_man}"
        );
        std::fs::write(
            snap.join("law/manifest.jsonl"),
            "{\"serial\":\"1\"}\n{\"serial\":\"2\"}\n",
        )
        .unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out, 1, &[], 64), Ok(0));

        // 5) 2.3 (3) cmd_scan: 부분집합 유효 XML과 폴백 유효 XML(이름공간·PI)은 종료 코드 0,
        //    깨진 XML(Defer 후 폴백 실패)은 종료 코드 1.
        let scan_dir = base.join("scan_cases");
        std::fs::create_dir_all(&scan_dir).unwrap();
        let f_fast_ok = scan_dir.join("fast_ok.xml");
        let f_ns_ok = scan_dir.join("ns_ok.xml");
        let f_broken = scan_dir.join("broken.xml");
        std::fs::write(&f_fast_ok, "<법령><조문>본문</조문></법령>").unwrap();
        std::fs::write(
            &f_ns_ok,
            "<?pi x?><ns:법령 xmlns:ns=\"urn:klaw\"><ns:조문>본문</ns:조문></ns:법령>",
        )
        .unwrap();
        std::fs::write(&f_broken, "<ns:법령 xmlns:ns=\"urn:klaw\"><ns:조문></ns:법령>").unwrap();
        assert_eq!(cmd_scan(&[f_fast_ok.clone(), f_ns_ok.clone()]), 0);
        assert_eq!(cmd_scan(&[f_fast_ok, f_broken]), 1);

        // 6) 2.3 (4) 깊게 중첩된 이름공간 문서(4,000단 고유 접두사 바인딩): 패닉·스택 오버플로·오류 접힘 없이
        //    비재귀 반복 파서가 정확히 집계(양성)하고, 미선언 접두사·확장 속성 중복은 거부(음성)한다.
        let depth = 4_000usize;
        let mut deep_ns = String::with_capacity(depth * 40);
        for d in 0..depth {
            deep_ns.push_str(&format!("<p{d}:n xmlns:p{d}=\"urn:ns:{d}\">"));
        }
        deep_ns.push_str("끝<!--c--><?p x?>값");
        for d in (0..depth).rev() {
            deep_ns.push_str(&format!("</p{d}:n>"));
        }
        let deep_res = audit_xml_bytes(deep_ns.as_bytes());
        assert!(deep_res.error.is_empty(), "{deep_res:?}");
        assert_eq!(deep_res.root, "{urn:ns:0}n");
        assert_eq!(deep_res.elements, depth as u64);
        assert_eq!(deep_res.chars, 2);

        let mut bad_deep_ns = "<p:root xmlns:p=\"urn:1\">".repeat(600);
        bad_deep_ns.push_str("<unbound:leaf/>");
        bad_deep_ns.push_str(&"</p:root>".repeat(600));
        assert!(
            audit_xml_bytes(bad_deep_ns.as_bytes())
                .error
                .starts_with("xml-invalid:"),
            "미선언 이름공간 접두사가 통과함"
        );
        let dup_expanded =
            "<root xmlns:a=\"urn:same\" xmlns:b=\"urn:same\" a:k=\"1\" b:k=\"2\"/>";
        assert!(
            audit_xml_bytes(dup_expanded.as_bytes())
                .error
                .starts_with("xml-invalid:"),
            "확장 이름공간 중복 속성이 통과함"
        );

        // 7) 2.3 (5) 대량 속성(10,000개) 선형 중복 검사: 빠른 스캐너와 폴백 경로 모두 즉시 통과·중복 거부
        let mut many_attrs_fast = String::from("<root");
        for k in 0..10_000 {
            many_attrs_fast.push_str(&format!(" a{k}=\"{k}\""));
        }
        many_attrs_fast.push_str("/>");
        let fast_many = audit_xml_bytes(many_attrs_fast.as_bytes());
        assert!(fast_many.error.is_empty() && fast_many.elements == 1);

        let mut many_attrs_dup_ns = String::from("<p:root xmlns:p=\"urn:k\"");
        for k in 0..5_000 {
            many_attrs_dup_ns.push_str(&format!(" a{k}=\"1\""));
        }
        many_attrs_dup_ns.push_str(" a42=\"dup\"/>");
        assert!(
            audit_xml_bytes(many_attrs_dup_ns.as_bytes())
                .error
                .starts_with("xml-invalid:")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    use super::buildsig_audit_test;

    #[test]
    fn inv10_audit_cache_sig_env_and_sibling_klaw_xml_closure() {
        let env_h = env!("KLAW_AUDIT_CODE_SEM_HASH");
        assert!(env_h.starts_with("KLW_CODE_") && env_h.len() == "KLW_CODE_".len() + 32);
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let mut live_reruns = Vec::new();
        let computed = buildsig_audit_test::compute_crate_code_sem_hash_emit(&manifest, |p| {
            live_reruns.push(p.to_path_buf());
        });
        assert_eq!(env_h, computed, "KLAW_AUDIT_CODE_SEM_HASH must match buildsig computation");
        assert!(
            live_reruns.iter().any(|p| p.ends_with("Cargo.lock")),
            "klaw-audit must emit rerun-if-changed for root Cargo.lock"
        );
        assert!(
            live_reruns.iter().any(|p| p.ends_with("klaw-xml/src/lib.rs")),
            "klaw-audit must emit rerun-if-changed for sibling path dep klaw-xml/src/lib.rs"
        );

        // 임시 미니 워크스페이스에서 형제 로컬 경로 의존성(klaw-xml) 프로덕션/주석/바이너리 글루 대조
        let ws = std::env::temp_dir().join(format!("klaw_audit_sib_closure_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let xml_dir = ws.join("crates/klaw-xml");
        let aud_dir = ws.join("crates/klaw-audit");
        std::fs::create_dir_all(xml_dir.join("src")).unwrap();
        std::fs::create_dir_all(aud_dir.join("src")).unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nklaw-xml = { path = \"crates/klaw-xml\" }\n",
        ).unwrap();
        std::fs::write(
            ws.join("Cargo.lock"),
            "version = 4\n[[package]]\nname = \"klaw-audit\"\nversion = \"0.1.0\"\ndependencies = [\"klaw-xml\"]\n[[package]]\nname = \"klaw-xml\"\nversion = \"0.1.0\"\n",
        ).unwrap();
        std::fs::write(xml_dir.join("Cargo.toml"), "[package]\nname = \"klaw-xml\"\nversion = \"0.1.0\"\n").unwrap();
        std::fs::write(xml_dir.join("src/lib.rs"), "pub fn xml_nesting_depth(_s: &str) -> usize { 1 }\n").unwrap();
        std::fs::write(xml_dir.join("src/main.rs"), "fn main() { println!(\"cli v1\"); }\n").unwrap();
        std::fs::write(
            aud_dir.join("Cargo.toml"),
            "[package]\nname = \"klaw-audit\"\nversion = \"0.1.0\"\n[dependencies]\nklaw-xml.workspace = true\n",
        ).unwrap();
        std::fs::write(aud_dir.join("src/main.rs"), "fn main() { let _ = 1; }\n").unwrap();

        let h0 = buildsig_audit_test::compute_crate_code_sem_hash(&aud_dir);
        // 음성 1: klaw-xml/src/lib.rs 주석 및 #[cfg(test)] 변경 -> klaw-audit 해시 불변
        std::fs::write(
            xml_dir.join("src/lib.rs"),
            "// comment\n#[cfg(test)] fn t() { assert_eq!(1, 1); }\npub fn xml_nesting_depth(_s: &str) -> usize { 1 }\n",
        ).unwrap();
        assert_eq!(h0, buildsig_audit_test::compute_crate_code_sem_hash(&aud_dir));
        // 음성 2: klaw-xml/src/main.rs (CLI 바이너리 전용) 변경 -> klaw-audit 해시 불변
        std::fs::write(xml_dir.join("src/main.rs"), "fn main() { println!(\"cli v2\"); }\n").unwrap();
        assert_eq!(h0, buildsig_audit_test::compute_crate_code_sem_hash(&aud_dir));
        // 양성: klaw-xml/src/lib.rs 프로덕션 로직 변경 -> klaw-audit 해시 즉시 회전
        std::fs::write(xml_dir.join("src/lib.rs"), "pub fn xml_nesting_depth(_s: &str) -> usize { 2 }\n").unwrap();
        assert_ne!(h0, buildsig_audit_test::compute_crate_code_sem_hash(&aud_dir));

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn inv10_audit_wrapper_stdout_rerun_if_changed_m3b() {
        if std::env::var_os("KLAW_AUDIT_WRAPPER_STDOUT_CHILD").is_some() {
            let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let h = buildsig_audit_test::compute_crate_code_sem_hash(&manifest);
            println!("KLAW_AUDIT_WRAPPER_CHILD_HASH={h}");
            return;
        }
        let exe = std::env::current_exe().expect("current_exe");
        let out = std::process::Command::new(&exe)
            .args([
                "--exact",
                "tests::inv10_audit_wrapper_stdout_rerun_if_changed_m3b",
                "--nocapture",
            ])
            .env("KLAW_AUDIT_WRAPPER_STDOUT_CHILD", "1")
            .output()
            .expect("spawn child test process");
        assert!(
            out.status.success(),
            "child wrapper probe failed: status={:?} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("KLAW_AUDIT_WRAPPER_CHILD_HASH=KLW_CODE_"),
            "child did not run wrapper: {stdout}"
        );
        let rerun_lines: Vec<&str> = stdout
            .lines()
            .filter(|l| l.starts_with("cargo:rerun-if-changed="))
            .collect();
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let ws_root = manifest.parent().unwrap().parent().unwrap().to_path_buf();
        let expected_lock =
            format!("cargo:rerun-if-changed={}", ws_root.join("Cargo.lock").display());
        assert!(
            rerun_lines.iter().any(|l| *l == expected_lock),
            "wrapper stdout missing root Cargo.lock rerun line: {rerun_lines:?}"
        );
        let expected_dep = format!(
            "cargo:rerun-if-changed={}",
            ws_root.join("crates/klaw-xml/src/lib.rs").display()
        );
        assert!(
            rerun_lines.iter().any(|l| *l == expected_dep),
            "wrapper stdout missing sibling klaw-xml/src/lib.rs rerun line: {rerun_lines:?}"
        );
        assert!(
            rerun_lines.len() >= 5,
            "expected full rerun instruction set on wrapper stdout, got: {rerun_lines:?}"
        );
    }

    #[test]
    fn inv10_audit_blk5_five_path_dep_forms_closure_controls() {
        let ws = std::env::temp_dir().join(format!("klaw_audit_blk5_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let aud = ws.join("crates/aud");
        let d_comma = ws.join("crates/dep,comma");
        let d_patch = ws.join("crates/dep_patch");
        let d_dot = ws.join("crates/dep_dot");
        let d_wsdot = ws.join("crates/dep_wsdot");
        let d_devname = ws.join("crates/dep_devname");
        let d_unused = ws.join("crates/dep_unused");

        for (dir, pkg_name) in [
            (&aud, "aud"),
            (&d_comma, "dep_comma"),
            (&d_patch, "dep_patch"),
            (&d_dot, "dep_dot"),
            (&d_wsdot, "dep_wsdot"),
            (&d_devname, "dev-dependencies"),
            (&d_unused, "dep_unused"),
        ] {
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
            std::fs::write(dir.join("src/lib.rs"), "pub fn v() -> u8 { 1 }\n").unwrap();
        }

        std::fs::write(
            ws.join("Cargo.toml"),
            concat!(
                "[workspace]\n",
                "members = [\"crates/aud\"]\n",
                "exclude = [\"crates/dep,comma\", \"crates/dep_patch\", \"crates/dep_dot\", \"crates/dep_wsdot\", \"crates/dep_devname\", \"crates/dep_unused\"]\n",
                "dependencies.dep_wsdot.path = \"crates/dep_wsdot\"\n",
                "[patch.crates-io]\n",
                "dep_patch = { path = \"crates/dep_patch\" }\n",
                "dep_unused = { path = \"crates/dep_unused\" }\n",
            ),
        )
        .unwrap();
        std::fs::write(
            ws.join("Cargo.lock"),
            concat!(
                "version = 4\n",
                "[[package]]\nname = \"aud\"\nversion = \"0.1.0\"\n",
                "dependencies = [\"dep_comma\", \"dep_patch\", \"dep_dot\", \"dep_wsdot\", \"dev-dependencies\"]\n",
                "[[package]]\nname = \"dep_comma\"\nversion = \"0.1.0\"\n",
                "[[package]]\nname = \"dep_patch\"\nversion = \"0.1.0\"\n",
                "[[package]]\nname = \"dep_dot\"\nversion = \"0.1.0\"\n",
                "[[package]]\nname = \"dep_wsdot\"\nversion = \"0.1.0\"\n",
                "[[package]]\nname = \"dev-dependencies\"\nversion = \"0.1.0\"\n",
                "[[package]]\nname = \"dep_unused\"\nversion = \"0.1.0\"\n",
            ),
        )
        .unwrap();
        std::fs::write(
            aud.join("Cargo.toml"),
            concat!(
                "dependencies.dep_dot.path = \"../dep_dot\"\n",
                "dependencies.dep_comma = { features = [\"a,b\"], path = \"../dep,comma\" }\n",
                "dependencies.dep_patch = \"0.1.0\"\n",
                "dependencies.dep_wsdot.workspace = true\n",
                "[package]\nname = \"aud\"\nversion = \"0.1.0\"\n",
                "[dependencies.dev-dependencies]\npath = \"../dep_devname\"\n",
            ),
        )
        .unwrap();

        let h0 = buildsig_audit_test::compute_crate_code_sem_hash(&aud);

        // 미사용 patch 변경은 불변
        std::fs::write(d_unused.join("src/lib.rs"), "pub fn v() -> u8 { 55 }\n").unwrap();
        assert_eq!(h0, buildsig_audit_test::compute_crate_code_sem_hash(&aud));

        // 5형태 각각 주석만 변경 시 불변, 프로덕션 변경 시 회전 후 원복 일치
        for (label, dir) in [
            ("comma_path", &d_comma),
            ("patch_crates_io", &d_patch),
            ("dotted_dep_path", &d_dot),
            ("workspace_dotted", &d_wsdot),
            ("dep_named_dev_dependencies", &d_devname),
        ] {
            std::fs::write(dir.join("src/lib.rs"), "// c\npub fn v() -> u8 { 1 }\n").unwrap();
            assert_eq!(
                h0,
                buildsig_audit_test::compute_crate_code_sem_hash(&aud),
                "{label}: comment edit must not rotate"
            );
            std::fs::write(dir.join("src/lib.rs"), "pub fn v() -> u8 { 8 }\n").unwrap();
            assert_ne!(
                h0,
                buildsig_audit_test::compute_crate_code_sem_hash(&aud),
                "{label}: source edit must rotate"
            );
            std::fs::write(dir.join("src/lib.rs"), "pub fn v() -> u8 { 1 }\n").unwrap();
            assert_eq!(
                h0,
                buildsig_audit_test::compute_crate_code_sem_hash(&aud),
                "{label}: restore must match baseline"
            );
        }

        let _ = std::fs::remove_dir_all(&ws);
    }
}


#[cfg(test)]
mod body_file_name_tests {
    use super::{body_file_name, run_snapshot_audit};

    #[test]
    fn long_serial_body_file_name_matches_fetch_rule() {
        assert_eq!(body_file_name("253527"), "253527.xml");
        assert_eq!(body_file_name(&"1".repeat(200)), format!("{}.xml", "1".repeat(200)));
        let long = vec!["5413257"; 60].join(",");
        let name = body_file_name(&long);
        assert!(name.starts_with("long-sha256-") && name.ends_with(".xml"), "{name}");
        assert_eq!(name, body_file_name(&long));
        let fake = format!("long-sha256-{}", "a".repeat(64));
        assert_ne!(body_file_name(&fake), format!("{fake}.xml"));
    }

    #[test]
    fn hashed_body_reverse_mapping_and_noncanonical_stem() {
        let base = std::env::temp_dir().join(format!("klaw_audit_hashed_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let snap = base.join("snap");
        let out = base.join("out");
        std::fs::create_dir_all(snap.join("lstrm/body")).unwrap();
        std::fs::create_dir_all(snap.join("lstrm/list")).unwrap();
        let long = "1".repeat(210);
        std::fs::write(
            snap.join("lstrm/catalog.jsonl"),
            format!("{{\"serial\":\"{long}\"}}\n"),
        )
        .unwrap();
        std::fs::write(
            snap.join("lstrm/manifest.jsonl"),
            format!("{{\"serial\":\"{long}\"}}\n"),
        )
        .unwrap();
        let hashed = snap.join("lstrm/body").join(body_file_name(&long));
        std::fs::write(&hashed, "<법령/>").unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out, 1, &[], 64), Ok(0));
        // 비표준 파일명으로 바꾸면 구조 오류다.
        std::fs::rename(&hashed, snap.join("lstrm/body").join(format!("{long}.xml"))).unwrap();
        assert_eq!(run_snapshot_audit(&snap, &out, 1, &[], 64), Ok(1));
        let _ = std::fs::remove_dir_all(&base);
    }
}
#[cfg(test)]
mod body_file_name_mutant_tests {
    use super::{body_file_name, run_snapshot_audit};
    use sha2::{Digest, Sha256};

    /// sha256 16진수를 `body_file_name` 을 거치지 않고 독립 계산한다.
    /// 기대값이 피검증 함수에서 파생되면 상수 다이제스트 뮤턴트를 잡지 못한다.
    fn sha256_hex_indep(s: &str) -> String {
        Sha256::digest(s.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn tmp(tag: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!(
            "klaw_audit_nb1_{tag}_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    /// `catalog.jsonl` + `body/*.xml` 최소 스냅샷을 검사하고 (종료코드, source_audit.json
    /// 본문)을 돌려준다. 기대 파일명은 호출자가 리터럴로 전달한다(자기참조 금지).
    fn run_snap(
        base: &std::path::Path,
        tag: &str,
        serials: &[&str],
        bodies: &[(&str, &str)],
    ) -> (i32, String) {
        let snap = base.join(format!("snap_{tag}"));
        std::fs::create_dir_all(snap.join("law/body")).unwrap();
        std::fs::create_dir_all(snap.join("law/list")).unwrap();
        let mut cat = String::new();
        for s in serials {
            cat.push_str(&format!("{{\"serial\":\"{s}\"}}\n"));
        }
        std::fs::write(snap.join("law/catalog.jsonl"), &cat).unwrap();
        // catalog 대 본문 대조(2609행)는 unavailable.jsonl 이 있을 때만 평가된다.
        std::fs::write(snap.join("law/unavailable.jsonl"), "").unwrap();
        for (name, xml) in bodies {
            std::fs::write(snap.join("law/body").join(name), xml).unwrap();
        }
        let out = base.join(format!("out_{tag}"));
        let rc = match run_snapshot_audit(&snap, &out, 1, &[], 64) {
            Ok(n) => n,
            Err((n, _)) => n,
        };
        let text = std::fs::read_to_string(out.join("source_audit.json")).unwrap_or_default();
        (rc, text)
    }

    /// 뮤턴트 A1(역매핑 무력화): `stem_to_serial` 을 참조하지 않으면 해시 본문 파일명이
    /// catalog serial 로 되돌아가지 않는다.
    #[test]
    fn inv10_a1_long_serial_hashed_body_reverse_maps() {
        let base = tmp("a1");
        let long = "7".repeat(210);
        let hashed = format!("long-sha256-{}.xml", sha256_hex_indep(&long));
        // 양성: 해시 본문 파일명이 catalog serial 로 역매핑되어 구조 오류가 없다.
        let (rc, text) = run_snap(&base, "pos", &[&long], &[(&hashed, "<법령/>")]);
        assert_eq!(rc, 0, "역매핑 실패: {text}");
        assert!(!text.contains("catalog에 없는 본문 serial"), "{text}");
        // 음성: 해시 파일명이 catalog 에 없으면 소스 밖 본문으로 남아야 한다.
        // catalog 는 비어 있으면 None 이 되어 대조 블록(2590)이 통째로 skip 되므로,
        // decoy serial 을 unavailable 로 덮어 catalog!=body+unavailable(2634) 를 맞춘다.
        let decoy = "5".repeat(210);
        let (rc2, text2) = run_snap(
            &base,
            "neg",
            &[&long, &decoy],
            &[(&hashed, "<법령/>"), ("stray.xml", "<법령/>")],
        );
        assert_eq!(rc2, 1, "{text2}");
        assert!(text2.contains("catalog에 없는 본문 serial"), "{text2}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 뮤턴트 A2(임계 200→240)·A8(임계 200→201): 200/201 경계 한 점 드리프트.
    /// 기대 파일명은 리터럴이므로 임계값이 어디로 움직여도 잡힌다.
    #[test]
    fn inv10_a2_a8_body_file_name_threshold_boundary_200_201() {
        let base = tmp("a2a8");
        let s200 = "3".repeat(200);
        let s201 = "3".repeat(201);
        let plain200 = format!("{}.xml", s200);
        let hashed201 = format!("long-sha256-{}.xml", sha256_hex_indep(&s201));
        // 양성: 200자는 평문, 201자는 해시 파일명이다.
        let (rc, text) = run_snap(&base, "pos", &[&s200, &s201], &[(&plain200, "<법령/>"), (&hashed201, "<법령/>")]);
        assert_eq!(rc, 0, "200/201 경계 파일명 오류: {text}");
        assert!(!text.contains("catalog에 없는 본문 serial"), "{text}");
        // 음성: 201자 serial 에 평문 파일명을 주면 해시 규칙과 어긋난 비표준 명명이다.
        let (rc2, text2) = run_snap(&base, "neg", &[&s201], &[(&format!("{s201}.xml"), "<법령/>")]);
        assert_eq!(rc2, 1, "{text2}");
        assert!(text2.contains("noncanonical:"), "{text2}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 뮤턴트 A4(noncanonical: 접두 제거→raw stem)·A6(noncanonical 분류 반전):
    /// 비표준 파일명은 `noncanonical:` 태그로 분류되어야 한다.
    #[test]
    fn inv10_a4_a6_noncanonical_stem_is_tagged() {
        let base = tmp("a4a6");
        let long = "9".repeat(210);
        let hashed = format!("long-sha256-{}.xml", sha256_hex_indep(&long));
        let plain_of_long = format!("{long}.xml");
        // 양성: 해시 필요한 serial 의 평문 파일명은 noncanonical 로 태그된다.
        let (rc, text) = run_snap(&base, "pos", &[&long], &[(&plain_of_long, "<법령/>")]);
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("noncanonical:"), "{text}");
        assert!(text.contains(&format!("noncanonical:{long}")), "{text}");
        // 음성: 표준 해시 파일명은 noncanonical 로 태그되지 않는다.
        let (rc2, text2) = run_snap(&base, "neg", &[&long], &[(&hashed, "<법령/>")]);
        assert_eq!(rc2, 0, "{text2}");
        assert!(!text2.contains("noncanonical:"), "{text2}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 뮤턴트 A5(평문 stem 을 항상 noncanonical 로 분류): 종료코드와 건수만으로는
    /// 관측되지 않으므로 source_audit.json 의 structural_errors 문구를 단언한다.
    #[test]
    fn inv10_a5_plain_stem_outside_catalog_is_not_tagged_noncanonical() {
        let base = tmp("a5");
        let plain = "4".repeat(50);
        let plain_file = format!("{plain}.xml");
        // 양성: catalog 밖 평문 stem 은 serial 로 취급되어 "catalog에 없는 본문 serial" 이다.
        // catalog 가 비면 None 이라 대조 블록(2590)이 skip 되므로 catalog 를 채우고
        // catalog 밖 평문 stem(stray.xml)을 본문에 넣어 대조 블록을 실제로 평가시킨다.
        let (rc, text) = run_snap(
            &base,
            "pos",
            &[&plain],
            &[(&plain_file, "<법령/>"), ("stray.xml", "<법령/>")],
        );
        assert_eq!(rc, 1, "{text}");
        assert!(text.contains("catalog에 없는 본문 serial"), "{text}");
        assert!(!text.contains("noncanonical:"), "평문 stem 이 noncanonical 로 오분류됨: {text}");
        // 음성: catalog 안 평문 stem 은 아무 구조 오류도 내지 않는다.
        let (rc2, text2) = run_snap(&base, "neg", &[&plain], &[(&plain_file, "<법령/>")]);
        assert_eq!(rc2, 0, "{text2}");
        assert!(!text2.contains("noncanonical:"), "{text2}");
        assert!(!text2.contains("catalog에 없는 본문 serial"), "{text2}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 뮤턴트 A10(상수 다이제스트): 해시 파일명이 serial 내용에만 의존하면 모든 긴
    /// serial 이 같은 이름으로 충돌한다. 기대 다이제스트는 독립 계산한 리터럴이다.
    #[test]
    fn inv10_a10_long_serial_digest_is_content_dependent() {
        let base = tmp("a10");
        let s1 = "1".repeat(210);
        let s2 = "2".repeat(210);
        let h1 = format!("long-sha256-{}.xml", sha256_hex_indep(&s1));
        let h2 = format!("long-sha256-{}.xml", sha256_hex_indep(&s2));
        assert_ne!(h1, h2, "서로 다른 긴 serial 이 같은 해시 파일명을 갖는다");
        // 양성: 두 해시 파일명이 모두 각자의 catalog serial 로 역매핑된다.
        let (rc, text) = run_snap(&base, "pos", &[&s1, &s2], &[(&h1, "<법령/>"), (&h2, "<법령/>")]);
        assert_eq!(rc, 0, "내용 의존 다이제스트 실패: {text}");
        assert!(!text.contains("본문 파일 serial 중복"), "{text}");
        // 음성: 한쪽만 있어도 나머지 한쪽은 "없는 catalog serial" 로 잡혀야 한다.
        let (rc2, text2) = run_snap(&base, "neg", &[&s1, &s2], &[(&h1, "<법령/>")]);
        assert_eq!(rc2, 1, "{text2}");
        assert!(text2.contains("본문도 unavailable도 없는 catalog serial"), "{text2}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 경계 회귀 고정: `body_file_name` 의 임계값과 해시 접두 규칙을 리터럴로 못박는다.
    /// 기존 시험은 기대값을 `body_file_name` 자신에서 파생해 임계값 드리프트를 잡지 못한다.
    #[test]
    fn inv10_body_file_name_literal_expectations() {
        assert_eq!(body_file_name(&"1".repeat(200)), format!("{}.xml", "1".repeat(200)));
        let long = "1".repeat(201);
        assert_eq!(
            body_file_name(&long),
            format!("long-sha256-{}.xml", sha256_hex_indep(&long))
        );
        // 대문자 16진수 접미사도 해시 규칙 대상이다(klaw-audit 뮤턴트 A_M6: 소문자 전용).
        let upper = format!("long-sha256-{}", "A".repeat(64));
        assert_eq!(
            body_file_name(&upper),
            format!("long-sha256-{}.xml", sha256_hex_indep(&upper))
        );
        let lower = format!("long-sha256-{}", "a".repeat(64));
        assert_eq!(
            body_file_name(&lower),
            format!("long-sha256-{}.xml", sha256_hex_indep(&lower))
        );
        // 접두사만 있고 64자리 16진수가 아닌 값은 해시 규칙 대상이 아니다(재귀 방지).
        // 음성 대조: 자리는 64자리지만 16진수 문자가 아니면 평문 통과다.
        let nonhex = format!("long-sha256-{}", "g".repeat(64));
        assert_eq!(body_file_name(&nonhex), format!("{nonhex}.xml"));
        let fake = "long-sha256-notahexdigest";
        assert_eq!(body_file_name(fake), format!("{fake}.xml"));
    }

    /// #139 수용기준: 고정 digest 벡터. 기대 hex 는 하드코딩 리터럴이며
    /// `sha256_hex_indep` 에서 파생하지 않는다 — 상수 다이제스트나 구현/도움말
    /// 쌍의 동시 드리프트에도 만족할 수 없는 드리프트 앵커다.
    #[test]
    fn inv10_fixed_digest_vector_literal_hex() {
        // 479 바이트 복합 serial(60 x "5413257" 을 "," 로 join) — #139 예시 벡터.
        let serial = vec!["5413257"; 60].join(",");
        assert_eq!(serial.len(), 479);
        assert_eq!(
            body_file_name(&serial),
            "long-sha256-fb7422ed9256438178b2bad864ecced761d3be4a5a034934c28b25b45abb439c.xml"
        );
        // 음성 대조: 한 글자만 달라도 다른 리터럴 이름이다 — 다이제스트가
        // 길이뿐 아니라 내용에 의존한다.
        let other = vec!["5413258"; 60].join(",");
        assert_eq!(
            body_file_name(&other),
            "long-sha256-0c83827877a54b1dfae02fabb689f7554e6d0cc109012e3d0431f971c5019efd.xml"
        );
    }
}
