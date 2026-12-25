//! 경량 Rust 토큰 스트림 정규화 SHA-256 해시 생성기 (`build.rs` 공유 모듈, `#22`, `#40`).
//!
//! - **Fail-closed (`INV-03`)**: 소스·매니페스트·워크스페이스 `Cargo.lock`·로컬 경로 의존 크레이트 중
//!   어느 하나라도 누락되거나 비정규 파일(깨진 심볼릭 링크·디렉터리·FIFO)·비UTF-8이면 즉시 패닉한다.
//!   모든 감시 경로는 존재 확인·읽기 전에 `cargo:rerun-if-changed=`를 먼저 방출해 누락 후 생성도 포착한다.
//! - **토큰 경계 보존 (`INV-06`)**: Rust 토큰 단위로 렉싱(`'\''`·`b'\''` 이스케이프 문자 리터럴 포함)한 뒤
//!   `#[cfg(test)]`·`#[cfg(all(..., test, ...))]` 아이템만 제외하고 단일 공백으로 직렬화한다.
//! - **TOML 따옴표 인식 정규화 (`INV-06`)**: `"..."`, `'...'`, `"""..."""`, `'''...'''` 내부 공백·개행·`#`
//!   (예: `Cargo.lock`의 `"git+...#<40-hex>"`)은 무손실 보존하고, 따옴표 바깥 `#` 주석(인라인 포함)·BOM·
//!   `CRLF -> LF`·빈 줄·구분자 주변 비의미 공백만 제거한다. 미종료 따옴표는 `RAW\0` 원문으로 폴백한다.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

#[allow(dead_code)]
pub fn compute_crate_code_sem_hash(manifest_dir: &Path) -> String {
    compute_crate_code_sem_hash_emit(manifest_dir, |p| {
        println!("cargo:rerun-if-changed={}", p.display());
    })
}

#[allow(dead_code)]
pub fn compute_crate_code_sem_hash_emit<F: FnMut(&Path)>(
    manifest_dir: &Path,
    mut emit_rerun: F,
) -> String {
    let mut hasher = Sha256State::new();
    hasher.update(b"klaw-buildsig-token-sha256-v3\0");

    // 1. 크레이트 src/**/*.rs (빈 src/ 또는 비정규 엔트리는 즉시 패닉)
    hash_crate_rs_tree(manifest_dir, false, "", &mut hasher, &mut emit_rerun);

    // 2. 크레이트 Cargo.toml (필수 정규 파일, fail-closed)
    let cargo_toml = manifest_dir.join("Cargo.toml");
    let toml_src = read_regular_utf8_or_panic(&cargo_toml, &mut emit_rerun);
    let toml_norm = strip_toml_comments(&toml_src);
    update_entry(&mut hasher, b"Cargo.toml", toml_norm.as_bytes());
    let pkg_name = parse_package_name(&toml_norm).unwrap_or_default();

    // 3. 크레이트 build.rs 및 공유 buildsig.rs (존재 시 포함, 비정규 엔트리는 패닉)
    let build_rs = manifest_dir.join("build.rs");
    if let Some(bs_src) = read_optional_regular_utf8_or_panic(&build_rs, &mut emit_rerun, false) {
        let bs_norm = normalize_rust_tokens(&bs_src);
        update_entry(&mut hasher, b"build.rs", bs_norm.as_bytes());
    }

    let ws_info = find_workspace_root(manifest_dir);
    let mut shared_cands = vec![manifest_dir.join("../buildsig.rs")];
    if let Some((ref ws_root, _)) = ws_info {
        shared_cands.push(ws_root.join("crates/buildsig.rs"));
    }
    for cand in shared_cands {
        if let Some(sbs_src) = read_optional_regular_utf8_or_panic(&cand, &mut emit_rerun, false) {
            let sbs_norm = normalize_rust_tokens(&sbs_src);
            update_entry(&mut hasher, b"shared/buildsig.rs", sbs_norm.as_bytes());
            break;
        }
    }

    // 4. 워크스페이스 루트 Cargo.toml, Cargo.lock (필수 fail-closed), rust-toolchain.toml
    //    및 로컬 path 형제 의존 크레이트 전이 클로저
    if let Some((ws_root, ws_src)) = ws_info {
        let ws_toml = ws_root.join("Cargo.toml");
        emit_rerun(&ws_toml);
        let ws_norm = strip_toml_comments(&ws_src);
        update_entry(&mut hasher, b"workspace/Cargo.toml", ws_norm.as_bytes());

        let ws_lock = ws_root.join("Cargo.lock");
        let lock_src = read_regular_utf8_or_panic(&ws_lock, &mut emit_rerun);
        let lock_closure = if pkg_name.is_empty() {
            strip_toml_comments(&lock_src)
        } else {
            extract_crate_lock_closure(&lock_src, &pkg_name)
        };
        let lock_key = format!("workspace/Cargo.lock#{pkg_name}");
        update_entry(&mut hasher, lock_key.as_bytes(), lock_closure.as_bytes());

        let ws_tc = ws_root.join("rust-toolchain.toml");
        if let Some(tc_src) = read_optional_regular_utf8_or_panic(&ws_tc, &mut emit_rerun, true) {
            let tc_norm = strip_toml_comments(&tc_src);
            update_entry(
                &mut hasher,
                b"workspace/rust-toolchain.toml",
                tc_norm.as_bytes(),
            );
        }

        let local_deps = collect_local_path_deps(
            manifest_dir,
            &toml_norm,
            Some((&ws_root, &ws_norm)),
            Some(&lock_src),
            &mut emit_rerun,
        );
        hash_local_deps(local_deps, &mut hasher, &mut emit_rerun);
    } else {
        let opt_lock = if has_patch_or_replace_entries(&toml_norm) {
            let lock_p = manifest_dir.join("Cargo.lock");
            read_optional_regular_utf8_or_panic(&lock_p, &mut emit_rerun, false)
        } else {
            None
        };
        let local_deps = collect_local_path_deps(
            manifest_dir,
            &toml_norm,
            None,
            opt_lock.as_deref(),
            &mut emit_rerun,
        );
        hash_local_deps(local_deps, &mut hasher, &mut emit_rerun);
    }

    let hex = hasher.finalize_hex();
    format!("KLW_CODE_{}", &hex[..32])
}

fn hash_local_deps<F: FnMut(&Path)>(
    local_deps: Vec<(String, PathBuf, String)>,
    hasher: &mut Sha256State,
    emit_rerun: &mut F,
) {
    for (dep_label, dep_dir, dep_toml_norm) in local_deps {
        let toml_key = format!("path_dep:{dep_label}/Cargo.toml");
        update_entry(hasher, toml_key.as_bytes(), dep_toml_norm.as_bytes());
        let dep_build = dep_dir.join("build.rs");
        if let Some(dbs_src) = read_optional_regular_utf8_or_panic(&dep_build, emit_rerun, false) {
            let dbs_norm = normalize_rust_tokens(&dbs_src);
            let b_key = format!("path_dep:{dep_label}/build.rs");
            update_entry(hasher, b_key.as_bytes(), dbs_norm.as_bytes());
        }
        let prefix = format!("path_dep:{dep_label}/");
        let has_lib = dep_dir.join("src/lib.rs").is_file();
        hash_crate_rs_tree(&dep_dir, has_lib, &prefix, hasher, emit_rerun);
    }
}

#[allow(dead_code)]
pub fn hash_normalized_str(src: &str) -> String {
    let norm = normalize_rust_tokens(src);
    let mut hasher = Sha256State::new();
    hasher.update(b"klaw-buildsig-str-v2\0");
    update_len_prefixed(&mut hasher, norm.as_bytes());
    let hex = hasher.finalize_hex();
    format!("KLW_CODE_{}", &hex[..32])
}

fn update_len_prefixed(hasher: &mut Sha256State, data: &[u8]) {
    hasher.update(&(data.len() as u64).to_le_bytes());
    hasher.update(data);
}

fn update_entry(hasher: &mut Sha256State, key: &[u8], val: &[u8]) {
    update_len_prefixed(hasher, key);
    hasher.update(&[0u8]);
    update_len_prefixed(hasher, val);
    hasher.update(&[0xffu8]);
}

fn read_regular_utf8_or_panic<F: FnMut(&Path)>(p: &Path, emit_rerun: &mut F) -> String {
    emit_rerun(p);
    let _lmeta = fs::symlink_metadata(p).unwrap_or_else(|e| {
        panic!("buildsig: required file missing or inaccessible {}: {e}", p.display())
    });
    let meta = fs::metadata(p).unwrap_or_else(|e| {
        panic!("buildsig: broken symlink or inaccessible {}: {e}", p.display())
    });
    if !meta.is_file() {
        panic!("buildsig: expected regular file at {}", p.display());
    }
    fs::read_to_string(p)
        .unwrap_or_else(|e| panic!("buildsig: failed to read UTF-8 file {}: {e}", p.display()))
}

fn read_optional_regular_utf8_or_panic<F: FnMut(&Path)>(
    p: &Path,
    emit_rerun: &mut F,
    always_emit: bool,
) -> Option<String> {
    if always_emit {
        emit_rerun(p);
    }
    match fs::symlink_metadata(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => panic!("buildsig: failed to stat {}: {e}", p.display()),
        Ok(_) => {
            if !always_emit {
                emit_rerun(p);
            }
            let meta = fs::metadata(p).unwrap_or_else(|e| {
                panic!("buildsig: broken symlink or inaccessible {}: {e}", p.display())
            });
            if !meta.is_file() {
                panic!("buildsig: expected regular file at {}", p.display());
            }
            Some(fs::read_to_string(p).unwrap_or_else(|e| {
                panic!("buildsig: failed to read UTF-8 file {}: {e}", p.display())
            }))
        }
    }
}

fn hash_crate_rs_tree<F: FnMut(&Path)>(
    crate_dir: &Path,
    lib_only: bool,
    key_prefix: &str,
    hasher: &mut Sha256State,
    emit_rerun: &mut F,
) {
    let src_dir = crate_dir.join("src");
    emit_rerun(&src_dir);
    let mut files: Vec<PathBuf> = Vec::new();
    let mut visited_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    if let Ok(canon) = fs::canonicalize(&src_dir) {
        visited_dirs.insert(canon);
    }
    collect_rs_files(&src_dir, &mut files, &mut visited_dirs, emit_rerun);
    let mut entries: Vec<(String, PathBuf)> = files
        .into_iter()
        .filter_map(|p| {
            let rel = p.strip_prefix(crate_dir).unwrap_or_else(|e| {
                panic!("buildsig: {} is not under {}: {e}", p.display(), crate_dir.display())
            });
            let rel_s = rel_posix(rel);
            if lib_only && (rel_s == "src/main.rs" || rel_s.starts_with("src/bin/")) {
                return None;
            }
            Some((rel_s, p))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries.dedup_by(|a, b| a.0 == b.0);
    if entries.is_empty() {
        panic!("buildsig: no Rust source files found under {}", src_dir.display());
    }
    for (rel_s, path) in entries {
        let src = read_regular_utf8_or_panic(&path, emit_rerun);
        let norm = normalize_rust_tokens(&src);
        let full_key = format!("{key_prefix}{rel_s}");
        update_entry(hasher, full_key.as_bytes(), norm.as_bytes());
    }
}

fn collect_rs_files<F: FnMut(&Path)>(
    dir: &Path,
    out: &mut Vec<PathBuf>,
    visited_dirs: &mut BTreeSet<PathBuf>,
    emit_rerun: &mut F,
) {
    let rd = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("buildsig: failed to read directory {}: {e}", dir.display()));
    for ent in rd {
        let ent = ent.unwrap_or_else(|e| {
            panic!("buildsig: directory entry error in {}: {e}", dir.display())
        });
        let p = ent.path();
        let meta = fs::metadata(&p).unwrap_or_else(|e| {
            panic!("buildsig: broken symlink or inaccessible entry {}: {e}", p.display())
        });
        if meta.is_dir() {
            let canon = fs::canonicalize(&p).unwrap_or_else(|e| {
                panic!("buildsig: failed to canonicalize directory {}: {e}", p.display())
            });
            if !visited_dirs.insert(canon) {
                panic!("buildsig: directory symlink cycle detected at {}", p.display());
            }
            emit_rerun(&p);
            collect_rs_files(&p, out, visited_dirs, emit_rerun);
        } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
            if !meta.is_file() {
                panic!("buildsig: non-regular Rust source at {}", p.display());
            }
            out.push(p);
        }
    }
}

fn rel_posix(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

fn find_workspace_root(manifest_dir: &Path) -> Option<(PathBuf, String)> {
    // 자기 자신(`[package]` + `[workspace]` 를 함께 가진 루트 패키지 워크스페이스)도 후보에 포함한다.
    let mut roots_to_scan: Vec<PathBuf> = Vec::new();
    for anc in manifest_dir.ancestors().take(9) {
        if !anc.as_os_str().is_empty() {
            roots_to_scan.push(anc.to_path_buf());
        }
    }
    if let Ok(canon) = fs::canonicalize(manifest_dir) {
        for anc in canon.ancestors().take(9) {
            if !anc.as_os_str().is_empty() && !roots_to_scan.iter().any(|x| x == anc) {
                roots_to_scan.push(anc.to_path_buf());
            }
        }
    }
    for anc in roots_to_scan {
        let cand = anc.join("Cargo.toml");
        match fs::symlink_metadata(&cand) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => panic!("buildsig: failed to stat ancestor {}: {e}", cand.display()),
            Ok(_) => {
                let meta = fs::metadata(&cand).unwrap_or_else(|e| {
                    panic!("buildsig: broken symlink at {}: {e}", cand.display())
                });
                if !meta.is_file() {
                    panic!("buildsig: non-regular Cargo.toml at {}", cand.display());
                }
                let src = fs::read_to_string(&cand).unwrap_or_else(|e| {
                    panic!("buildsig: failed to read {}: {e}", cand.display())
                });
                if has_unquoted_workspace_section(&src) {
                    return Some((anc, src));
                }
            }
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TomlScalar {
    Str(String),
    Bool(bool),
    Other,
}

struct TomlFlatParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> TomlFlatParser<'a> {
    fn new(raw: &'a str) -> Self {
        let s = raw.strip_prefix("RAW\0").unwrap_or(raw);
        let s = s.strip_prefix('\u{feff}').unwrap_or(s);
        Self {
            src: s,
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws_and_comments(&mut self, allow_newlines: bool) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b' ' || b == b'\t' || (allow_newlines && (b == b'\n' || b == b'\r')) {
                self.pos += 1;
            } else if b == b'#' {
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn skip_to_eol(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
            self.pos += 1;
        }
        if self.pos < self.bytes.len() {
            self.pos += 1;
        }
    }

    fn parse_hex_scalar(&mut self, digits: usize) -> Option<char> {
        if self.pos + digits > self.bytes.len() {
            return None;
        }
        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + digits]).ok()?;
        let code = u32::from_str_radix(hex, 16).ok()?;
        let ch = char::from_u32(code)?;
        self.pos += digits;
        Some(ch)
    }

    fn unescape_into(&mut self, buf: &mut String) -> Option<()> {
        if self.pos >= self.bytes.len() {
            return None;
        }
        let esc = self.bytes[self.pos];
        self.pos += 1;
        match esc {
            b'"' => buf.push('"'),
            b'\\' => buf.push('\\'),
            b'/' => buf.push('/'),
            b'b' => buf.push('\x08'),
            b'f' => buf.push('\x0c'),
            b'n' => buf.push('\n'),
            b'r' => buf.push('\r'),
            b't' => buf.push('\t'),
            b'e' => buf.push('\x1b'),
            b'x' => buf.push(self.parse_hex_scalar(2)?),
            b'u' => buf.push(self.parse_hex_scalar(4)?),
            b'U' => buf.push(self.parse_hex_scalar(8)?),
            _ => {
                let prev = self.pos - 1;
                let ch = self.src[prev..].chars().next()?;
                self.pos = prev + ch.len_utf8();
                buf.push(ch);
            }
        }
        Some(())
    }

    fn parse_string_any(&mut self) -> Option<String> {
        if self.bytes[self.pos..].starts_with(b"\"\"\"") {
            self.pos += 3;
            if self.bytes[self.pos..].starts_with(b"\r\n") {
                self.pos += 2;
            } else if self.pos < self.bytes.len() && self.bytes[self.pos] == b'\n' {
                self.pos += 1;
            }
            let mut buf = String::new();
            while self.pos < self.bytes.len() {
                if self.bytes[self.pos..].starts_with(b"\"\"\"") {
                    let mut q = 0usize;
                    while self.pos + q < self.bytes.len() && self.bytes[self.pos + q] == b'"' {
                        q += 1;
                    }
                    let extra = q.saturating_sub(3);
                    for _ in 0..extra {
                        buf.push('"');
                    }
                    self.pos += q;
                    return Some(buf);
                }
                if self.bytes[self.pos] == b'\\' {
                    self.pos += 1;
                    let mut p2 = self.pos;
                    while p2 < self.bytes.len() && matches!(self.bytes[p2], b' ' | b'\t') {
                        p2 += 1;
                    }
                    if p2 < self.bytes.len()
                        && (self.bytes[p2] == b'\n' || self.bytes[p2..].starts_with(b"\r\n"))
                    {
                        while p2 < self.bytes.len()
                            && matches!(self.bytes[p2], b' ' | b'\t' | b'\r' | b'\n')
                        {
                            p2 += 1;
                        }
                        self.pos = p2;
                        continue;
                    }
                    self.unescape_into(&mut buf)?;
                } else if self.bytes[self.pos..].starts_with(b"\r\n") {
                    buf.push('\n');
                    self.pos += 2;
                } else {
                    let ch = self.src[self.pos..].chars().next()?;
                    buf.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
            return None;
        }
        if self.bytes[self.pos..].starts_with(b"'''") {
            self.pos += 3;
            if self.bytes[self.pos..].starts_with(b"\r\n") {
                self.pos += 2;
            } else if self.pos < self.bytes.len() && self.bytes[self.pos] == b'\n' {
                self.pos += 1;
            }
            let mut buf = String::new();
            while self.pos < self.bytes.len() {
                if self.bytes[self.pos..].starts_with(b"'''") {
                    let mut q = 0usize;
                    while self.pos + q < self.bytes.len() && self.bytes[self.pos + q] == b'\'' {
                        q += 1;
                    }
                    let extra = q.saturating_sub(3);
                    for _ in 0..extra {
                        buf.push('\'');
                    }
                    self.pos += q;
                    return Some(buf);
                }
                if self.bytes[self.pos..].starts_with(b"\r\n") {
                    buf.push('\n');
                    self.pos += 2;
                } else {
                    let ch = self.src[self.pos..].chars().next()?;
                    buf.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
            return None;
        }
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'"' {
            self.pos += 1;
            let mut buf = String::new();
            while self.pos < self.bytes.len() {
                let b = self.bytes[self.pos];
                if b == b'"' {
                    self.pos += 1;
                    return Some(buf);
                }
                if b == b'\n' || b == b'\r' {
                    return None;
                }
                if b == b'\\' {
                    self.pos += 1;
                    self.unescape_into(&mut buf)?;
                } else {
                    let ch = self.src[self.pos..].chars().next()?;
                    buf.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
            return None;
        }
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'\'' {
            self.pos += 1;
            let start = self.pos;
            while self.pos < self.bytes.len() {
                let b = self.bytes[self.pos];
                if b == b'\'' {
                    let s = self.src[start..self.pos].to_string();
                    self.pos += 1;
                    return Some(s);
                }
                if b == b'\n' || b == b'\r' {
                    return None;
                }
                self.pos += 1;
            }
            return None;
        }
        None
    }

    fn parse_key_segment(&mut self) -> Option<String> {
        self.skip_ws_and_comments(false);
        if self.pos >= self.bytes.len() {
            return None;
        }
        if matches!(self.bytes[self.pos], b'"' | b'\'') {
            return self.parse_string_any();
        }
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let ch = self.src[self.pos..].chars().next()?;
            if ch.is_whitespace()
                || matches!(
                    ch,
                    '.' | '=' | '[' | ']' | '{' | '}' | ',' | '#' | '"' | '\''
                )
            {
                break;
            }
            self.pos += ch.len_utf8();
        }
        if self.pos == start {
            None
        } else {
            Some(self.src[start..self.pos].to_string())
        }
    }

    fn parse_key_path(&mut self) -> Option<Vec<String>> {
        let mut segs = vec![self.parse_key_segment()?];
        loop {
            self.skip_ws_and_comments(false);
            if self.pos < self.bytes.len() && self.bytes[self.pos] == b'.' {
                self.pos += 1;
                self.skip_ws_and_comments(false);
                segs.push(self.parse_key_segment()?);
            } else {
                break;
            }
        }
        Some(segs)
    }

    fn skip_array(&mut self) {
        if self.pos >= self.bytes.len() || self.bytes[self.pos] != b'[' {
            return;
        }
        self.pos += 1;
        let mut depth = 1usize;
        while self.pos < self.bytes.len() && depth > 0 {
            self.skip_ws_and_comments(true);
            if self.pos >= self.bytes.len() {
                break;
            }
            let b = self.bytes[self.pos];
            if b == b'"' || b == b'\'' {
                if self.parse_string_any().is_none() {
                    self.pos += 1;
                }
            } else if b == b'[' {
                depth += 1;
                self.pos += 1;
            } else if b == b']' {
                depth -= 1;
                self.pos += 1;
            } else {
                let ch = self.src[self.pos..].chars().next().unwrap();
                self.pos += ch.len_utf8();
            }
        }
    }

    fn parse_value(&mut self, prefix: &[String], out: &mut Vec<(Vec<String>, TomlScalar)>) {
        self.skip_ws_and_comments(false);
        if self.pos >= self.bytes.len() {
            return;
        }
        let b = self.bytes[self.pos];
        if b == b'"' || b == b'\'' {
            if let Some(s) = self.parse_string_any() {
                out.push((prefix.to_vec(), TomlScalar::Str(s)));
            }
            return;
        }
        if b == b'{' {
            self.pos += 1;
            loop {
                self.skip_ws_and_comments(true);
                if self.pos >= self.bytes.len() {
                    break;
                }
                if self.bytes[self.pos] == b'}' {
                    self.pos += 1;
                    break;
                }
                let entry_start = self.pos;
                if let Some(sub_key) = self.parse_key_path() {
                    self.skip_ws_and_comments(true);
                    if self.pos < self.bytes.len() && self.bytes[self.pos] == b'=' {
                        self.pos += 1;
                        let mut full = prefix.to_vec();
                        full.extend(sub_key);
                        self.parse_value(&full, out);
                    }
                    self.skip_ws_and_comments(true);
                    if self.pos < self.bytes.len() && self.bytes[self.pos] == b',' {
                        self.pos += 1;
                        continue;
                    }
                    if self.pos < self.bytes.len() && self.bytes[self.pos] == b'}' {
                        self.pos += 1;
                        break;
                    }
                }
                if self.pos == entry_start {
                    let ch = self.src[self.pos..].chars().next().unwrap();
                    self.pos += ch.len_utf8();
                }
            }
            return;
        }
        if b == b'[' {
            self.skip_array();
            out.push((prefix.to_vec(), TomlScalar::Other));
            return;
        }
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let c = self.bytes[self.pos];
            if matches!(c, b'\n' | b'\r' | b'#' | b',' | b'}' | b']') {
                break;
            }
            self.pos += 1;
        }
        let raw = self.src[start..self.pos].trim();
        let scalar = match raw {
            "true" => TomlScalar::Bool(true),
            "false" => TomlScalar::Bool(false),
            _ => TomlScalar::Other,
        };
        out.push((prefix.to_vec(), scalar));
    }
}

fn parse_toml_flat(src: &str) -> Vec<(Vec<String>, TomlScalar)> {
    let mut p = TomlFlatParser::new(src);
    let mut out: Vec<(Vec<String>, TomlScalar)> = Vec::new();
    let mut dummy: Vec<(Vec<String>, TomlScalar)> = Vec::new();
    let mut cur_table: Vec<String> = Vec::new();
    let mut in_aot = false;

    loop {
        p.skip_ws_and_comments(true);
        if p.pos >= p.bytes.len() {
            break;
        }
        let step_start = p.pos;
        if p.bytes[p.pos..].starts_with(b"[[") {
            p.pos += 2;
            let _ = p.parse_key_path();
            p.skip_ws_and_comments(false);
            if p.bytes[p.pos..].starts_with(b"]]") {
                p.pos += 2;
            } else {
                p.skip_to_eol();
            }
            in_aot = true;
            cur_table.clear();
        } else if p.bytes[p.pos] == b'[' {
            p.pos += 1;
            if let Some(hdr) = p.parse_key_path() {
                p.skip_ws_and_comments(false);
                if p.pos < p.bytes.len() && p.bytes[p.pos] == b']' {
                    p.pos += 1;
                    in_aot = false;
                    cur_table = hdr;
                    out.push((cur_table.clone(), TomlScalar::Other));
                } else {
                    p.skip_to_eol();
                }
            } else {
                p.skip_to_eol();
            }
        } else if let Some(kpath) = p.parse_key_path() {
            p.skip_ws_and_comments(false);
            if p.pos < p.bytes.len() && p.bytes[p.pos] == b'=' {
                p.pos += 1;
                if in_aot {
                    dummy.clear();
                    p.parse_value(&[], &mut dummy);
                } else {
                    let mut full = cur_table.clone();
                    full.extend(kpath);
                    p.parse_value(&full, &mut out);
                }
            } else {
                p.skip_to_eol();
            }
        } else {
            p.skip_to_eol();
        }
        if p.pos == step_start {
            p.skip_to_eol();
        }
    }
    out
}

fn has_unquoted_workspace_section(toml_src: &str) -> bool {
    let norm = strip_toml_comments(toml_src);
    if norm.starts_with("RAW\0") {
        return false;
    }
    parse_toml_flat(toml_src)
        .iter()
        .any(|(segs, _)| segs.first().map(String::as_str) == Some("workspace"))
}

fn has_patch_or_replace_entries(toml_norm: &str) -> bool {
    parse_toml_flat(toml_norm)
        .iter()
        .any(|(segs, _)| matches!(segs.first().map(String::as_str), Some("patch" | "replace")))
}

fn parse_package_name(toml_norm: &str) -> Option<String> {
    parse_package_field(toml_norm, "name")
}

fn parse_package_version(toml_norm: &str) -> Option<String> {
    parse_package_field(toml_norm, "version")
}

fn parse_package_field(toml_norm: &str, field: &str) -> Option<String> {
    for (segs, val) in parse_toml_flat(toml_norm) {
        if segs.len() == 2 && segs[0] == "package" && segs[1] == field {
            if let TomlScalar::Str(s) = val {
                return Some(s);
            }
        }
    }
    None
}

#[derive(Default, Clone, Debug)]
struct WsDepSpec {
    paths: BTreeSet<String>,
    package: Option<String>,
}

fn parse_workspace_deps(ws_norm: &str) -> BTreeMap<String, WsDepSpec> {
    let mut map: BTreeMap<String, WsDepSpec> = BTreeMap::new();
    for (segs, val) in parse_toml_flat(ws_norm) {
        if segs.len() >= 3
            && segs[0] == "workspace"
            && segs[1] == "dependencies"
            && !segs[2].is_empty()
        {
            let spec = map.entry(segs[2].clone()).or_default();
            if segs.len() == 4 {
                if segs[3] == "path" {
                    if let TomlScalar::Str(p) = val {
                        spec.paths.insert(p);
                    }
                } else if segs[3] == "package" {
                    if let TomlScalar::Str(pkg) = val {
                        spec.package = Some(pkg);
                    }
                }
            }
        }
    }
    map
}

#[derive(Default)]
struct PatchEntrySpec {
    paths: BTreeSet<String>,
    package: Option<String>,
}

fn parse_patch_path_deps(base_dir: &Path, toml_norm: &str) -> BTreeMap<String, BTreeSet<PathBuf>> {
    let mut patch_entries: BTreeMap<(String, String), PatchEntrySpec> = BTreeMap::new();
    let mut replace_entries: BTreeMap<String, PatchEntrySpec> = BTreeMap::new();

    for (segs, val) in parse_toml_flat(toml_norm) {
        if segs.len() == 4
            && segs[0] == "patch"
            && !segs[1].is_empty()
            && !segs[2].is_empty()
        {
            let ent = patch_entries
                .entry((segs[1].clone(), segs[2].clone()))
                .or_default();
            if segs[3] == "path" {
                if let TomlScalar::Str(p) = val {
                    ent.paths.insert(p);
                }
            } else if segs[3] == "package" {
                if let TomlScalar::Str(pkg) = val {
                    ent.package = Some(pkg);
                }
            }
        } else if segs.len() == 3 && segs[0] == "replace" && !segs[1].is_empty() {
            let ent = replace_entries.entry(segs[1].clone()).or_default();
            if segs[2] == "path" {
                if let TomlScalar::Str(p) = val {
                    ent.paths.insert(p);
                }
            } else if segs[2] == "package" {
                if let TomlScalar::Str(pkg) = val {
                    ent.package = Some(pkg);
                }
            }
        }
    }

    let mut out: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
    for ((_source, patch_key), ent) in patch_entries {
        let target_pkg = ent.package.unwrap_or(patch_key);
        if target_pkg.is_empty() {
            continue;
        }
        for rel_p in ent.paths {
            if !rel_p.is_empty() {
                out.entry(target_pkg.clone())
                    .or_default()
                    .insert(base_dir.join(rel_p));
            }
        }
    }
    for (spec_key, ent) in replace_entries {
        let default_pkg = spec_key
            .split(':')
            .next()
            .unwrap_or(&spec_key)
            .trim()
            .to_string();
        let target_pkg = ent.package.unwrap_or(default_pkg);
        if target_pkg.is_empty() {
            continue;
        }
        for rel_p in ent.paths {
            if !rel_p.is_empty() {
                out.entry(target_pkg.clone())
                    .or_default()
                    .insert(base_dir.join(rel_p));
            }
        }
    }
    out
}

fn canon_prod_or_build_dep_kind(seg: &str) -> Option<&'static str> {
    match seg {
        "dependencies" => Some("dependencies"),
        "build-dependencies" | "build_dependencies" => Some("build-dependencies"),
        _ => None,
    }
}

#[derive(Default)]
struct CrateDepSpec {
    has_decl: bool,
    direct_paths: BTreeSet<String>,
    workspace_true: bool,
    package_rename: Option<String>,
}

fn parse_crate_direct_local_and_external_deps(
    crate_dir: &Path,
    toml_norm: &str,
    ws: Option<(&Path, &BTreeMap<String, WsDepSpec>)>,
) -> (Vec<(String, PathBuf)>, BTreeSet<String>) {
    // 의존 키(별칭)를 보존해 `dep01 = { package = "dep", path = ... }` 와
    // `dep02 = { package = "dep", path = ... }` 처럼 같은 package 이름의 별칭 path deps 가
    // 서로 덮어쓰이지 않게 하며, `dev-dependencies` 라는 이름의 일반 의존성도
    // `[dev-dependencies]` 섹션과 정확히 구분한다.
    let mut specs: BTreeMap<(Option<String>, &'static str, String), CrateDepSpec> = BTreeMap::new();

    for (segs, val) in parse_toml_flat(toml_norm) {
        let parsed = if segs.len() >= 2 {
            canon_prod_or_build_dep_kind(&segs[0]).and_then(|kind| {
                if !segs[1].is_empty() {
                    Some((None, kind, &segs[1], &segs[2..]))
                } else {
                    None
                }
            })
        } else {
            None
        }
        .or_else(|| {
            if segs.len() >= 4 && segs[0] == "target" && !segs[1].is_empty() && !segs[3].is_empty()
            {
                canon_prod_or_build_dep_kind(&segs[2])
                    .map(|kind| (Some(segs[1].clone()), kind, &segs[3], &segs[4..]))
            } else {
                None
            }
        });

        let Some((target_cfg, kind, dep_key, tail)) = parsed else {
            continue;
        };
        let entry = specs
            .entry((target_cfg, kind, dep_key.clone()))
            .or_default();
        if tail.is_empty() {
            if matches!(val, TomlScalar::Str(_)) {
                entry.has_decl = true;
            }
        } else {
            entry.has_decl = true;
            if tail.len() == 1 {
                match tail[0].as_str() {
                    "path" => {
                        if let TomlScalar::Str(p) = val {
                            entry.direct_paths.insert(p);
                        }
                    }
                    "workspace" => {
                        if val == TomlScalar::Bool(true) {
                            entry.workspace_true = true;
                        }
                    }
                    "package" => {
                        if let TomlScalar::Str(pkg) = val {
                            entry.package_rename = Some(pkg);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let mut out: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
    let mut external_prod_pkgs: BTreeSet<String> = BTreeSet::new();

    for ((_target_cfg, _kind, dep_key), spec) in specs {
        if !spec.has_decl {
            continue;
        }
        for p in &spec.direct_paths {
            out.entry(dep_key.clone())
                .or_default()
                .insert(crate_dir.join(p));
        }
        if spec.workspace_true {
            if let Some((ws_root, ws_map)) = ws {
                if let Some(ws_spec) = ws_map.get(&dep_key) {
                    if !ws_spec.paths.is_empty() {
                        for rel_p in &ws_spec.paths {
                            out.entry(dep_key.clone())
                                .or_default()
                                .insert(ws_root.join(rel_p));
                        }
                    } else {
                        let actual = spec
                            .package_rename
                            .as_deref()
                            .or(ws_spec.package.as_deref())
                            .unwrap_or(&dep_key);
                        external_prod_pkgs.insert(actual.to_string());
                    }
                } else {
                    let actual = spec.package_rename.as_deref().unwrap_or(&dep_key);
                    external_prod_pkgs.insert(actual.to_string());
                }
            } else {
                let actual = spec.package_rename.as_deref().unwrap_or(&dep_key);
                external_prod_pkgs.insert(actual.to_string());
            }
        } else if spec.direct_paths.is_empty() {
            let actual = spec.package_rename.as_deref().unwrap_or(&dep_key);
            external_prod_pkgs.insert(actual.to_string());
        }
    }

    let local_list = out
        .into_iter()
        .flat_map(|(alias, paths)| paths.into_iter().map(move |p| (alias.clone(), p)))
        .collect();
    (local_list, external_prod_pkgs)
}

fn collect_local_path_deps<F: FnMut(&Path)>(
    root_crate_dir: &Path,
    root_toml_norm: &str,
    ws: Option<(&Path, &str)>,
    lock_src: Option<&str>,
    emit_rerun: &mut F,
) -> Vec<(String, PathBuf, String)> {
    let ws_parsed = ws.map(|(r, s)| (r, parse_workspace_deps(s)));
    let ws_ref = ws_parsed.as_ref().map(|(r, m)| (*r, m));

    let patch_dirs: BTreeMap<String, BTreeSet<PathBuf>> = match ws {
        Some((ws_root, ws_norm)) => parse_patch_path_deps(ws_root, ws_norm),
        None => parse_patch_path_deps(root_crate_dir, root_toml_norm),
    };

    let root_canon =
        fs::canonicalize(root_crate_dir).unwrap_or_else(|_| root_crate_dir.to_path_buf());
    let mut visited_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    visited_dirs.insert(root_canon.clone());

    let mut collected: Vec<(String, Option<String>, PathBuf, String)> = Vec::new();
    let (direct_locals, root_ext_pkgs) =
        parse_crate_direct_local_and_external_deps(root_crate_dir, root_toml_norm, ws_ref);
    let mut queue: VecDeque<(String, PathBuf)> = direct_locals.into_iter().collect();

    let enqueue_patched = |ext_pkgs: &BTreeSet<String>, q: &mut VecDeque<(String, PathBuf)>| {
        if patch_dirs.is_empty() || ext_pkgs.is_empty() {
            return;
        }
        let candidates = match lock_src {
            Some(ls) => reachable_lock_pkg_names_from_seeds(ls, ext_pkgs),
            None => ext_pkgs.clone(),
        };
        for pkg in candidates {
            if let Some(dirs) = patch_dirs.get(&pkg) {
                for dir in dirs {
                    q.push_back((pkg.clone(), dir.clone()));
                }
            }
        }
    };
    enqueue_patched(&root_ext_pkgs, &mut queue);

    while let Some((dep_key, dep_dir)) = queue.pop_front() {
        let canon = fs::canonicalize(&dep_dir).unwrap_or_else(|_| dep_dir.clone());
        // 같은 경로를 가리키는 별칭·전이 경로는 한 번만 추적한다(경로 중복 제거).
        // 루트 크레이트 자신도 visited_dirs 에 미리 들어 있어 자기 참조에서 멈춘다.
        if !visited_dirs.insert(canon.clone()) {
            continue;
        }
        let dep_toml_path = dep_dir.join("Cargo.toml");
        let dep_toml_src = read_regular_utf8_or_panic(&dep_toml_path, emit_rerun);
        let dep_toml_norm = strip_toml_comments(&dep_toml_src);
        let actual_name = parse_package_name(&dep_toml_norm).unwrap_or_else(|| dep_key.clone());
        let version = parse_package_version(&dep_toml_norm);
        let (next_locals, next_ext_pkgs) =
            parse_crate_direct_local_and_external_deps(&dep_dir, &dep_toml_norm, ws_ref);
        for next in next_locals {
            queue.push_back(next);
        }
        enqueue_patched(&next_ext_pkgs, &mut queue);
        collected.push((actual_name, version, canon, dep_toml_norm));
    }

    // 해시 키 라벨: 이름이 같은 별칭 path deps 를 구분하도록 `name@version` 을 쓴다.
    // 버전이 없거나 같은 라벨이 겹치면 워크스페이스 루트 기준 상대 경로 순으로 `#1`, `#2` 를 붙인다.
    let rel_base = ws_ref
        .and_then(|(r, _)| fs::canonicalize(r).ok())
        .unwrap_or_else(|| root_canon.clone());
    let mut entries: Vec<(String, String, PathBuf, String)> = collected
        .into_iter()
        .map(|(name, version, canon, norm)| {
            let label = match version.as_deref() {
                Some(v) if !v.is_empty() => format!("{name}@{v}"),
                _ => name,
            };
            let rel = canon
                .strip_prefix(&rel_base)
                .map(rel_posix)
                .unwrap_or_else(|_| rel_posix(&canon));
            (label, rel, canon, norm)
        })
        .collect();
    entries.sort_by(|a, b| (a.0.as_str(), a.1.as_str()).cmp(&(b.0.as_str(), b.1.as_str())));

    let mut result: Vec<(String, PathBuf, String)> = Vec::with_capacity(entries.len());
    let mut start = 0;
    while start < entries.len() {
        let mut end = start + 1;
        while end < entries.len() && entries[end].0 == entries[start].0 {
            end += 1;
        }
        if end - start == 1 {
            let (label, _, canon, norm) = entries[start].clone();
            result.push((label, canon, norm));
        } else {
            for (ord, (label, _, canon, norm)) in entries[start..end].iter().enumerate() {
                result.push((format!("{label}#{}", ord + 1), canon.clone(), norm.clone()));
            }
        }
        start = end;
    }
    result
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct LockDep {
    name: String,
    version: Option<String>,
    source: Option<String>,
}

impl LockDep {
    /// `Cargo.lock` `dependencies` 항목 문자열(`"name"`, `"name version"`, `"name version (source)"`)을
    /// 구조화한다. 버전·소스 수식어를 버리면 같은 이름의 다른 버전 엣지가 충돌한다.
    fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if s.is_empty() {
            return None;
        }
        let (head, source) = match s.find('(') {
            Some(pos) => {
                let src = s[pos..]
                    .trim()
                    .strip_prefix('(')?
                    .strip_suffix(')')?
                    .trim();
                if src.is_empty() {
                    return None;
                }
                (s[..pos].trim(), Some(src.to_string()))
            }
            None => (s, None),
        };
        let mut parts = head.split_whitespace();
        let name = parts.next()?.to_string();
        let version = parts.next().map(|v| v.to_string());
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            name,
            version,
            source,
        })
    }

    fn canonical(&self) -> String {
        match (&self.version, &self.source) {
            (Some(v), Some(src)) => format!("{} {} ({})", self.name, v, src),
            (Some(v), None) => format!("{} {}", self.name, v),
            (None, Some(src)) => format!("{} ({})", self.name, src),
            (None, None) => self.name.clone(),
        }
    }
}

#[derive(Default)]
struct LockPkg {
    name: String,
    version: String,
    source: String,
    checksum: String,
    deps: Vec<LockDep>,
}

fn parse_lock_packages(lock_src: &str) -> (String, Vec<LockPkg>, BTreeMap<String, Vec<usize>>) {
    fn push_dep_items(items: &str, deps: &mut Vec<LockDep>) {
        for item in items.split(',') {
            let Some(s) = item
                .trim()
                .strip_prefix('"')
                .and_then(|x| x.strip_suffix('"'))
            else {
                continue;
            };
            let dep = LockDep::parse(s).unwrap_or_else(|| LockDep {
                name: s.split_whitespace().next().unwrap_or("").to_string(),
                version: None,
                source: None,
            });
            if !dep.name.is_empty() {
                deps.push(dep);
            }
        }
    }

    let cleaned = strip_toml_comments(lock_src);
    let mut pkgs: Vec<LockPkg> = Vec::new();
    let mut cur: Option<LockPkg> = None;
    let mut in_deps = false;
    for raw_line in cleaned.lines() {
        let line = raw_line.trim();
        if line == "[[package]]" {
            if let Some(p) = cur.take() {
                if !p.name.is_empty() {
                    pkgs.push(p);
                }
            }
            cur = Some(LockPkg::default());
            in_deps = false;
            continue;
        }
        let Some(p) = cur.as_mut() else {
            continue;
        };
        if in_deps {
            if line.starts_with(']') {
                in_deps = false;
                continue;
            }
            push_dep_items(line, &mut p.deps);
            continue;
        }
        if let Some(v) = extract_toml_str_kv(line, "name") {
            p.name = v.to_string();
        } else if let Some(v) = extract_toml_str_kv(line, "version") {
            p.version = v.to_string();
        } else if let Some(v) = extract_toml_str_kv(line, "source") {
            p.source = v.to_string();
        } else if let Some(v) = extract_toml_str_kv(line, "checksum") {
            p.checksum = v.to_string();
        } else if let Some(rest) = strip_toml_key_eq(line, "dependencies") {
            if let Some(after_open) = rest.strip_prefix('[') {
                if let Some(inner) = after_open.strip_suffix(']') {
                    push_dep_items(inner, &mut p.deps);
                } else {
                    push_dep_items(after_open, &mut p.deps);
                    in_deps = true;
                }
            }
        }
    }
    if let Some(p) = cur.take() {
        if !p.name.is_empty() {
            pkgs.push(p);
        }
    }

    let mut by_name: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, p) in pkgs.iter().enumerate() {
        by_name.entry(p.name.clone()).or_default().push(idx);
    }
    (cleaned, pkgs, by_name)
}

fn walk_lock_bfs(
    pkgs: &[LockPkg],
    by_name: &BTreeMap<String, Vec<usize>>,
    seeds: impl IntoIterator<Item = usize>,
) -> BTreeSet<usize> {
    let mut visited: BTreeSet<usize> = BTreeSet::new();
    let mut queue: VecDeque<usize> = VecDeque::new();
    for seed in seeds {
        if visited.insert(seed) {
            queue.push_back(seed);
        }
    }
    while let Some(idx) = queue.pop_front() {
        let deps = pkgs[idx].deps.clone();
        for dep in deps {
            let Some(name_indices) = by_name.get(&dep.name) else {
                continue;
            };
            let mut matched: Vec<usize> = name_indices
                .iter()
                .copied()
                .filter(|&j| {
                    dep.version
                        .as_deref()
                        .is_none_or(|v| pkgs[j].version == v)
                        && dep
                            .source
                            .as_deref()
                            .is_none_or(|s| pkgs[j].source == s)
                })
                .collect();
            if matched.is_empty() {
                // 수식어가 어떤 엔트리와도 맞지 않으면 과소 무효화 대신 이름 단위 후보로 폴백한다.
                matched = name_indices.clone();
            }
            for j in matched {
                if visited.insert(j) {
                    queue.push_back(j);
                }
            }
        }
    }
    visited
}

fn reachable_lock_pkg_names_from_seeds(
    lock_src: &str,
    seed_names: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut out = seed_names.clone();
    if seed_names.is_empty() {
        return out;
    }
    let (_cleaned, pkgs, by_name) = parse_lock_packages(lock_src);
    let seed_indices: Vec<usize> = seed_names
        .iter()
        .filter_map(|n| by_name.get(n))
        .flat_map(|v| v.iter().copied())
        .collect();
    for idx in walk_lock_bfs(&pkgs, &by_name, seed_indices) {
        out.insert(pkgs[idx].name.clone());
    }
    out
}

/// `Cargo.lock` 에서 `root_pkg` 의 전이적 의존 클로저(`name\tversion\tsource\tchecksum\tdeps`)만 결정적으로 추출한다.
/// - `dependencies` 항목의 버전·소스 수식어(`"foo 1.0.0"`, `"foo 1.0.0 (source)"`)를 보존하고 BFS 를
///   패키지 인덱스(`(name, version, source)`) 단위로 수행해 같은 이름의 미사용 다른 버전을 끌어오지 않는다.
/// - 무관한 형제 크레이트(예: `klaw-gpu`, `klaw-impact`) 전용 의존 변경에는 해시가 흔들리지 않고,
///   `root_pkg` 가 직·간접으로 링크하는 로컬/외부 의존성 변경에는 즉시 회전한다.
/// - 만약 `Cargo.lock` 에서 `root_pkg` 엔트리를 찾지 못하면 과소 무효화 방지를 위해
///   `strip_toml_comments(lock_src)` 전체로 안전 폴백하고, 의존 지정자의 수식어가 어떤 엔트리와도
///   맞지 않으면 이름 단위 후보로 폴백한다 (`INV-03`).
#[allow(dead_code)]
pub fn extract_crate_lock_closure(lock_src: &str, root_pkg: &str) -> String {
    let (cleaned, pkgs, by_name) = parse_lock_packages(lock_src);
    let root_indices = match by_name.get(root_pkg) {
        Some(v) if !v.is_empty() => v.clone(),
        _ => return format!("FALLBACK_FULL_LOCK\n{cleaned}"),
    };
    // 로컬 워크스페이스 멤버(root)는 source 가 비어 있다. 같은 이름의 레지스트리 패키지가 함께 있어도
    // 로컬 엔트리를 루트 시드로 우선한다.
    let local_roots: Vec<usize> = root_indices
        .iter()
        .copied()
        .filter(|&idx| pkgs[idx].source.is_empty())
        .collect();
    let seeds = if local_roots.is_empty() {
        root_indices
    } else {
        local_roots
    };

    // BFS 를 이름이 아닌 패키지 인덱스 단위로 수행하고, 의존 지정자의 버전·소스 수식어로 대상을 좁힌다.
    let visited = walk_lock_bfs(&pkgs, &by_name, seeds);

    let mut rows: Vec<String> = Vec::new();
    for idx in visited {
        let p = &pkgs[idx];
        let mut sorted_deps: Vec<String> = p.deps.iter().map(LockDep::canonical).collect();
        sorted_deps.sort();
        sorted_deps.dedup();
        rows.push(format!(
            "{}\t{}\t{}\t{}\t{}",
            p.name,
            p.version,
            p.source,
            p.checksum,
            sorted_deps.join(",")
        ));
    }
    rows.sort();
    rows.join("\n")
}

fn strip_toml_key_eq<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(key)?.trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    Some(rest)
}

fn extract_toml_str_kv<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let rest = strip_toml_key_eq(line, key)?;
    strip_toml_string_literal(rest)
}

/// TOML 문자열 값(`"..."` 기본 문자열, `'...'` 리터럴 문자열, `"""..."""`·`'''...'''`
/// 다중줄 문자열 구분자)을 벗겨낸다.
fn strip_toml_string_literal(s: &str) -> Option<&str> {
    let s = s.trim();
    for triple in ["\"\"\"", "'''"] {
        if let Some(inner) = s.strip_prefix(triple).and_then(|x| x.strip_suffix(triple)) {
            return Some(inner.trim_start_matches('\n').trim_end());
        }
    }
    if let Some(inner) = s.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
        return Some(inner);
    }
    s.strip_prefix('\'').and_then(|x| x.strip_suffix('\''))
}

/// TOML/`Cargo.lock` 주석·공백 정규화기 (`#38` Round 2 A-NB1, B-NB2).
/// - 단일·다중 줄 문자열(`"..."`, `'...'`, `"""..."""`, `'''...'''`) 내부 공백·개행·`#` 문자는 무손실 보존해
///   다중 줄 문자열 선두 공백 차이(`"""\n  hello\n"""` vs `"""\nhello\n"""`) 충돌을 방지한다 (`INV-06`).
/// - 문자열 바깥의 `#` 주석(전체 줄 및 인라인 주석)·`CRLF -> LF`·빈 줄을 제거하고,
///   구분자(`=`, `,`, `[`, `]`, `{`, `}`) 주변의 비의미 공백을 정규화한다.
/// - 닫히지 않은 문자열 등 비정상 TOML 은 `RAW\0<norm_lf>` 로 안전 폴백한다.
#[allow(dead_code)]
pub fn strip_toml_comments(src: &str) -> String {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let norm_lf = src.replace("\r\n", "\n");
    let bytes = norm_lf.as_bytes();
    let mut cleaned = String::with_capacity(norm_lf.len());
    let mut i = 0usize;
    let mut line_buf = String::new();
    let mut in_multiline = false;

    let flush_line = |line: &mut String, out: &mut String, keep_raw_ws: bool| {
        if keep_raw_ws {
            out.push_str(line);
            out.push('\n');
        } else {
            let norm_line = collapse_toml_unquoted_ws(line);
            if !norm_line.is_empty() {
                out.push_str(&norm_line);
                out.push('\n');
            }
        }
        line.clear();
    };

    while i < bytes.len() {
        // """ ... """ 다중 줄 기본 문자열
        if bytes[i..].starts_with(b"\"\"\"") {
            line_buf.push_str("\"\"\"");
            i += 3;
            in_multiline = true;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    let ch = norm_lf[i..].chars().next().unwrap();
                    line_buf.push(ch);
                    i += ch.len_utf8();
                    if i < bytes.len() {
                        let next_ch = norm_lf[i..].chars().next().unwrap();
                        if next_ch == '\n' {
                            flush_line(&mut line_buf, &mut cleaned, true);
                        } else {
                            line_buf.push(next_ch);
                        }
                        i += next_ch.len_utf8();
                    }
                    continue;
                }
                if bytes[i..].starts_with(b"\"\"\"") {
                    while i + 3 < bytes.len() && bytes[i + 3] == b'"' {
                        line_buf.push('"');
                        i += 1;
                    }
                    line_buf.push_str("\"\"\"");
                    i += 3;
                    closed = true;
                    break;
                }
                if bytes[i] == b'\n' {
                    flush_line(&mut line_buf, &mut cleaned, true);
                    i += 1;
                } else {
                    let ch = norm_lf[i..].chars().next().unwrap();
                    line_buf.push(ch);
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return format!("RAW\0{norm_lf}");
            }
            continue;
        }

        // ''' ... ''' 다중 줄 리터럴 문자열
        if bytes[i..].starts_with(b"'''") {
            line_buf.push_str("'''");
            i += 3;
            in_multiline = true;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i..].starts_with(b"'''") {
                    while i + 3 < bytes.len() && bytes[i + 3] == b'\'' {
                        line_buf.push('\'');
                        i += 1;
                    }
                    line_buf.push_str("'''");
                    i += 3;
                    closed = true;
                    break;
                }
                if bytes[i] == b'\n' {
                    flush_line(&mut line_buf, &mut cleaned, true);
                    i += 1;
                } else {
                    let ch = norm_lf[i..].chars().next().unwrap();
                    line_buf.push(ch);
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return format!("RAW\0{norm_lf}");
            }
            continue;
        }

        // "..." 단일 줄 기본 문자열
        if bytes[i] == b'"' {
            line_buf.push('"');
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    line_buf.push('\\');
                    i += 1;
                    if i >= bytes.len() {
                        return format!("RAW\0{norm_lf}");
                    }
                    let ch = norm_lf[i..].chars().next().unwrap();
                    line_buf.push(ch);
                    i += ch.len_utf8();
                } else if bytes[i] == b'"' {
                    line_buf.push('"');
                    i += 1;
                    closed = true;
                    break;
                } else if bytes[i] == b'\n' {
                    return format!("RAW\0{norm_lf}");
                } else {
                    let ch = norm_lf[i..].chars().next().unwrap();
                    line_buf.push(ch);
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return format!("RAW\0{norm_lf}");
            }
            continue;
        }

        // '...' 단일 줄 리터럴 문자열
        if bytes[i] == b'\'' {
            line_buf.push('\'');
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    line_buf.push('\'');
                    i += 1;
                    closed = true;
                    break;
                } else if bytes[i] == b'\n' {
                    return format!("RAW\0{norm_lf}");
                } else {
                    let ch = norm_lf[i..].chars().next().unwrap();
                    line_buf.push(ch);
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return format!("RAW\0{norm_lf}");
            }
            continue;
        }

        // 문자열 바깥 주석 (전체 줄 및 인라인 `#`)
        if bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        if bytes[i] == b'\n' {
            flush_line(&mut line_buf, &mut cleaned, in_multiline);
            in_multiline = false;
            i += 1;
            continue;
        }

        let ch = norm_lf[i..].chars().next().unwrap();
        line_buf.push(ch);
        i += ch.len_utf8();
    }
    if !line_buf.is_empty() {
        flush_line(&mut line_buf, &mut cleaned, in_multiline);
    }
    cleaned
}

fn collapse_toml_unquoted_ws(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let bytes = trimmed.as_bytes();
    let mut out = String::with_capacity(trimmed.len());
    let mut i = 0usize;
    let mut prev_ws = false;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"\"\"\"") {
            out.push_str(&trimmed[i..]);
            break;
        }
        if bytes[i..].starts_with(b"'''") {
            out.push_str(&trimmed[i..]);
            break;
        }
        if bytes[i] == b'"' {
            prev_ws = false;
            out.push('"');
            i += 1;
            while i < bytes.len() {
                let ch = trimmed[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
                if ch == '\\' && i < bytes.len() {
                    let esc = trimmed[i..].chars().next().unwrap();
                    out.push(esc);
                    i += esc.len_utf8();
                } else if ch == '"' {
                    break;
                }
            }
            continue;
        }
        if bytes[i] == b'\'' {
            prev_ws = false;
            out.push('\'');
            i += 1;
            while i < bytes.len() {
                let ch = trimmed[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
                if ch == '\'' {
                    break;
                }
            }
            continue;
        }
        let ch = trimmed[i..].chars().next().unwrap();
        i += ch.len_utf8();
        if ch.is_whitespace() {
            prev_ws = true;
        } else {
            if prev_ws
                && !out.ends_with(['=', '[', ']', '{', '}', ','])
                && !matches!(ch, '=' | '[' | ']' | '{' | '}' | ',')
            {
                out.push(' ');
            }
            prev_ws = false;
            out.push(ch);
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tok<'a> {
    Ident(&'a str),
    Punct(&'a str),
    Literal(&'a str),
}

impl<'a> Tok<'a> {
    fn as_str(self) -> &'a str {
        match self {
            Tok::Ident(s) | Tok::Punct(s) | Tok::Literal(s) => s,
        }
    }
}

/// 주석·비의미 공백·`#[cfg(test)]`/`#[cfg(all(test, ...))]`/`#[cfg_attr(test, ...)]` 를 토큰 단위로 제거하고,
/// 토큰 경계를 단일 공백으로 분리해 직렬화한다. 토큰화 불가 시 원문 바이트(`RAW\0<src>`)로 안전 폴백한다.
///
/// *참고 (`INV-06`)*: 중첩 제네릭 닫힘 `Vec<Vec<u8>>` 대 `Vec<Vec<u8> >` 는 Rust 렉서 규칙과 동일하게
/// 각각 `>>` 단일 연산자 토큰과 `>` `>` 두 토큰으로 구분 직렬화된다(과잉 무효화 방향만 발생, `rustfmt` 정준형은 `>>`).
#[allow(dead_code)]
pub fn normalize_rust_tokens(src: &str) -> String {
    let Ok(tokens) = lex_rust_tokens(src) else {
        return format!("RAW\0{src}");
    };
    let Ok(filtered) = filter_cfg_test_tokens(&tokens) else {
        return format!("RAW\0{src}");
    };
    let mut out = String::with_capacity(src.len());
    for (idx, tok) in filtered.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push_str(tok.as_str());
    }
    out
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn prev_is_ident_byte(bytes: &[u8], i: usize) -> bool {
    if i == 0 {
        return false;
    }
    let b = bytes[i - 1];
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn lex_rust_tokens(src: &str) -> Result<Vec<Tok<'_>>, ()> {
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        // 줄 주석 //
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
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
            if depth != 0 {
                return Err(());
            }
            continue;
        }

        // 원시 문자열: r"...", r#"..."#, br#"..."#, cr#"..."#
        if !prev_is_ident_byte(bytes, i) {
            if let Some(end) = match_raw_string(bytes, i)? {
                out.push(Tok::Literal(&src[i..end]));
                i = end;
                continue;
            }
        }

        // 바이트 문자 리터럴: b'...'
        if !prev_is_ident_byte(bytes, i)
            && bytes[i] == b'b'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'\''
        {
            let end = match_char_literal(bytes, i + 1).ok_or(())?;
            out.push(Tok::Literal(&src[i..end]));
            i = end;
            continue;
        }

        // 일반 문자열 / 바이트 문자열 / C 문자열: "...", b"...", c"..."
        if bytes[i] == b'"'
            || (!prev_is_ident_byte(bytes, i)
                && (bytes[i] == b'b' || bytes[i] == b'c')
                && i + 1 < bytes.len()
                && bytes[i + 1] == b'"')
        {
            let start = i;
            if bytes[i] != b'"' {
                i += 1;
            }
            i += 1; // 여는 "
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 1;
                    if i >= bytes.len() {
                        return Err(());
                    }
                    let ch = src[i..].chars().next().ok_or(())?;
                    i += ch.len_utf8();
                } else if bytes[i] == b'"' {
                    i += 1;
                    closed = true;
                    break;
                } else {
                    let ch = src[i..].chars().next().ok_or(())?;
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return Err(());
            }
            out.push(Tok::Literal(&src[start..i]));
            continue;
        }

        // 문자 리터럴 vs 라이프타임 ('a, 'static, '_)
        if bytes[i] == b'\'' {
            if let Some(end) = match_char_literal(bytes, i) {
                out.push(Tok::Literal(&src[i..end]));
                i = end;
                continue;
            }
            if let Some(ch) = src[i + 1..].chars().next() {
                if ch.is_alphabetic() || ch == '_' {
                    let mut j = i + 1 + ch.len_utf8();
                    while j < bytes.len() {
                        let c = src[j..].chars().next().unwrap();
                        if is_ident_char(c) {
                            j += c.len_utf8();
                        } else {
                            break;
                        }
                    }
                    out.push(Tok::Literal(&src[i..j]));
                    i = j;
                    continue;
                }
            }
            out.push(Tok::Punct("'"));
            i += 1;
            continue;
        }

        let ch = src[i..].chars().next().ok_or(())?;
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }

        if is_ident_char(ch) {
            let start = i;
            i += ch.len_utf8();
            while i < bytes.len() {
                let c = src[i..].chars().next().unwrap();
                if is_ident_char(c) {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
            out.push(Tok::Ident(&src[start..i]));
            continue;
        }

        // 다중 문자 Rust 연산자 (최장 일치)
        let rem = &src[i..];
        let multi = [
            "<<=", ">>=", "..=", "...", "&&", "||", "<<", ">>", "<=", ">=", "==", "!=", "->", "=>",
            "::", "..", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=",
        ];
        let mut matched_op = None;
        for op in multi {
            if rem.starts_with(op) {
                matched_op = Some(op);
                break;
            }
        }
        if let Some(op) = matched_op {
            out.push(Tok::Punct(op));
            i += op.len();
        } else {
            let len = ch.len_utf8();
            out.push(Tok::Punct(&src[i..i + len]));
            i += len;
        }
    }
    Ok(out)
}

fn match_raw_string(bytes: &[u8], i: usize) -> Result<Option<usize>, ()> {
    let mut j = i;
    if bytes[j] == b'b' || bytes[j] == b'c' {
        j += 1;
        if j >= bytes.len() {
            return Ok(None);
        }
    }
    if bytes[j] != b'r' {
        return Ok(None);
    }
    j += 1;
    let mut hashes = 0usize;
    while j < bytes.len() && bytes[j] == b'#' {
        hashes += 1;
        j += 1;
    }
    if j >= bytes.len() || bytes[j] != b'"' {
        return Ok(None);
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
                return Ok(Some(j + 1 + hashes));
            }
        }
        j += 1;
    }
    Err(())
}

fn match_char_literal(bytes: &[u8], i: usize) -> Option<usize> {
    if i + 2 >= bytes.len() {
        return None;
    }
    if bytes[i + 1] == b'\\' {
        if i + 3 >= bytes.len() || bytes[i + 2] == b'\n' || bytes[i + 2] == b'\r' {
            return None;
        }
        let mut j = i + 3;
        while j < bytes.len() && j <= i + 16 {
            if bytes[j] == b'\'' {
                return Some(j + 1);
            }
            if bytes[j] == b'\n' || bytes[j] == b'\r' {
                return None;
            }
            j += 1;
        }
        None
    } else {
        let s = std::str::from_utf8(&bytes[i + 1..]).ok()?;
        let ch = s.chars().next()?;
        if ch == '\'' || ch == '\n' || ch == '\r' {
            return None;
        }
        let after = i + 1 + ch.len_utf8();
        if after < bytes.len() && bytes[after] == b'\'' {
            Some(after + 1)
        } else {
            None
        }
    }
}

fn filter_cfg_test_tokens<'a>(tokens: &[Tok<'a>]) -> Result<Vec<Tok<'a>>, ()> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut i = 0usize;
    while i < tokens.len() {
        // `#![cfg_attr(test, ...)]` 크레이트 내부 test 전용 속성은 속성 자체만 제거한다.
        if let Some(inner_end) = match_inner_attr(tokens, i)? {
            let inner = &tokens[i + 3..inner_end - 1];
            if is_test_only_cfg_attr(inner) {
                i = inner_end;
                continue;
            }
            out.extend_from_slice(&tokens[i..inner_end]);
            i = inner_end;
            continue;
        }
        // 연속된 외부 속성 묶음(`#[derive(...)] #[cfg(test)] ...`) 전체를 한 단위로 검사한다.
        if let Some(first_end) = match_outer_attr(tokens, i)? {
            let mut attrs = vec![(i, first_end)];
            let mut j = first_end;
            while let Some(next_end) = match_outer_attr(tokens, j)? {
                attrs.push((j, next_end));
                j = next_end;
            }
            let any_test_cfg = attrs
                .iter()
                .any(|&(s, e)| is_test_only_cfg(&tokens[s + 2..e - 1]));
            if any_test_cfg {
                let in_generic_params = attr_inside_generic_params(tokens, i);
                i = skip_annotated_item(tokens, j, in_generic_params)?;
                continue;
            }
            for &(s, e) in &attrs {
                let inner = &tokens[s + 2..e - 1];
                if !is_test_only_cfg_attr(inner) {
                    out.extend_from_slice(&tokens[s..e]);
                }
            }
            i = j;
            continue;
        }
        out.push(tokens[i]);
        i += 1;
    }
    Ok(out)
}

/// `#![ ... ]` 크레이트/모듈 내부 속성의 끝 인덱스를 반환한다.
fn match_inner_attr(tokens: &[Tok<'_>], i: usize) -> Result<Option<usize>, ()> {
    if i + 3 >= tokens.len() {
        return Ok(None);
    }
    if tokens[i] != Tok::Punct("#")
        || tokens[i + 1] != Tok::Punct("!")
        || tokens[i + 2] != Tok::Punct("[")
    {
        return Ok(None);
    }
    let mut depth = 0i32;
    let mut j = i + 2;
    while j < tokens.len() {
        match tokens[j] {
            Tok::Punct("[") => depth += 1,
            Tok::Punct("]") => {
                depth -= 1;
                if depth == 0 {
                    return Ok(Some(j + 1));
                }
            }
            _ => {}
        }
        j += 1;
    }
    Err(())
}

/// `#[ ... ]` 외부 속성(단 `#![ ... ]` 크레이트 내부 속성은 제외)의 끝 인덱스를 반환한다.
fn match_outer_attr(tokens: &[Tok<'_>], i: usize) -> Result<Option<usize>, ()> {
    if i + 2 >= tokens.len() {
        return Ok(None);
    }
    if tokens[i] != Tok::Punct("#") || tokens[i + 1] != Tok::Punct("[") {
        return Ok(None);
    }
    let mut depth = 0i32;
    let mut j = i + 1;
    while j < tokens.len() {
        match tokens[j] {
            Tok::Punct("[") => depth += 1,
            Tok::Punct("]") => {
                depth -= 1;
                if depth == 0 {
                    return Ok(Some(j + 1));
                }
            }
            _ => {}
        }
        j += 1;
    }
    Err(())
}

fn is_test_only_pred(pred: &[Tok<'_>]) -> bool {
    if pred == [Tok::Ident("test")] {
        return true;
    }
    if pred.len() >= 4
        && pred[0] == Tok::Ident("all")
        && pred[1] == Tok::Punct("(")
        && pred[pred.len() - 1] == Tok::Punct(")")
    {
        let all_inner = &pred[2..pred.len() - 1];
        let mut depth = 0i32;
        for slice in all_inner.split(|t| match t {
            Tok::Punct("(") => {
                depth += 1;
                false
            }
            Tok::Punct(")") => {
                depth -= 1;
                false
            }
            Tok::Punct(",") if depth == 0 => true,
            _ => false,
        }) {
            if is_test_only_pred(slice) {
                return true;
            }
        }
    }
    false
}

/// `cfg(test)` 또는 `cfg(all(..., test, ...))` 처럼 비-test 빌드에서 항상 비활성인 조건만 참을 반환한다.
fn is_test_only_cfg(inner: &[Tok<'_>]) -> bool {
    if inner.len() < 4
        || inner[0] != Tok::Ident("cfg")
        || inner[1] != Tok::Punct("(")
        || inner[inner.len() - 1] != Tok::Punct(")")
    {
        return false;
    }
    is_test_only_pred(&inner[2..inner.len() - 1])
}

/// `cfg_attr(test, ...)` 또는 `cfg_attr(all(..., test, ...), ...)` 처럼 비-test 빌드에서
/// 속성 자체가 완전히 사라지는 조건부 속성만 참을 반환한다 (`#38` Round 2 A-NB2).
fn is_test_only_cfg_attr(inner: &[Tok<'_>]) -> bool {
    if inner.len() < 6
        || inner[0] != Tok::Ident("cfg_attr")
        || inner[1] != Tok::Punct("(")
        || inner[inner.len() - 1] != Tok::Punct(")")
    {
        return false;
    }
    let args = &inner[2..inner.len() - 1];
    let mut depth = 0i32;
    for (idx, tok) in args.iter().enumerate() {
        match tok {
            Tok::Punct("(" | "[" | "{") => depth += 1,
            Tok::Punct(")" | "]" | "}") => depth -= 1,
            Tok::Punct(",") if depth == 0 => {
                return is_test_only_pred(&args[..idx]);
            }
            _ => {}
        }
    }
    false
}

fn is_top_item_keyword(tok: Tok<'_>) -> bool {
    matches!(
        tok,
        Tok::Ident("fn")
            | Tok::Ident("mod")
            | Tok::Ident("struct")
            | Tok::Ident("enum")
            | Tok::Ident("union")
            | Tok::Ident("trait")
            | Tok::Ident("impl")
            | Tok::Ident("type")
            | Tok::Ident("const")
            | Tok::Ident("static")
            | Tok::Ident("use")
            | Tok::Ident("extern")
            | Tok::Ident("macro_rules")
    )
}

/// `#[cfg(test)]` 속성 묶음이 제네릭 매개변수 목록(`<...>`) 안에 붙어 있는지 판정한다.
///
/// 예: `struct S<#[cfg(test)] T>`, `fn f<A: Into<Vec<u8>>, #[cfg(test)] T = Vec<u8>>()`.
/// 속성 위치에서 뒤로 훑어 같은 중첩 수준의 짝 없는 `<` 를 만나면 참이다. 이미 닫힌 제네릭
/// 인수(예: 앞 경계의 `Into<Vec<u8>>`)는 역방향 깊이로 건너뛰고, 중첩 0에서 여는 `(`·`[`·`{`
/// 또는 `;` 를 만나면 속성이 제네릭 목록 밖(함수 매개변수·구조체 필드·블록문 등)이므로 거짓이다.
fn attr_inside_generic_params(tokens: &[Tok<'_>], attr_start: usize) -> bool {
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;
    let mut closed_angle = 0i32;
    let mut k = attr_start;
    while k > 0 {
        k -= 1;
        match tokens[k] {
            Tok::Punct(")") => paren += 1,
            Tok::Punct("]") => bracket += 1,
            Tok::Punct("}") => brace += 1,
            Tok::Punct("(") => {
                if paren > 0 {
                    paren -= 1;
                } else {
                    return false;
                }
            }
            Tok::Punct("[") => {
                if bracket > 0 {
                    bracket -= 1;
                } else {
                    return false;
                }
            }
            Tok::Punct("{") => {
                if brace > 0 {
                    brace -= 1;
                } else {
                    return false;
                }
            }
            Tok::Punct(">") if paren == 0 && bracket == 0 && brace == 0 => closed_angle += 1,
            Tok::Punct(">>") if paren == 0 && bracket == 0 && brace == 0 => closed_angle += 2,
            Tok::Punct("<") if paren == 0 && bracket == 0 && brace == 0 => {
                if closed_angle > 0 {
                    closed_angle -= 1;
                } else {
                    return true;
                }
            }
            Tok::Punct("<<") if paren == 0 && bracket == 0 && brace == 0 => {
                if closed_angle >= 2 {
                    closed_angle -= 2;
                } else {
                    return true;
                }
            }
            Tok::Punct(";") if paren == 0 && bracket == 0 && brace == 0 => return false,
            _ => {}
        }
    }
    false
}

fn skip_annotated_item(
    tokens: &[Tok<'_>],
    start: usize,
    in_generic_params: bool,
) -> Result<usize, ()> {
    let mut j = start;
    // 가시성 수식어 `pub` 또는 `pub(...)` 건너뛰기
    if j < tokens.len() && tokens[j] == Tok::Ident("pub") {
        j += 1;
        if j < tokens.len() && tokens[j] == Tok::Punct("(") {
            let mut d = 0i32;
            while j < tokens.len() {
                match tokens[j] {
                    Tok::Punct("(") => d += 1,
                    Tok::Punct(")") => {
                        d -= 1;
                        if d == 0 {
                            j += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
        }
    }
    // 함수/아이템 수식어 건너뛰기 (`default`, `async`, `unsafe`, `extern "..."`)
    while j < tokens.len() {
        match tokens[j] {
            Tok::Ident("default") | Tok::Ident("async") => j += 1,
            Tok::Ident("unsafe") => j += 1,
            Tok::Ident("extern") => {
                if matches!(tokens.get(j + 1), Some(Tok::Ident("crate"))) {
                    break;
                }
                j += 1;
                if j < tokens.len() && matches!(tokens[j], Tok::Literal(_)) {
                    j += 1;
                }
            }
            _ => break,
        }
    }
    if j >= tokens.len() {
        return Err(());
    }

    let is_const_block =
        tokens[j] == Tok::Ident("const") && tokens.get(j + 1) == Some(&Tok::Punct("{"));
    // 제네릭 매개변수 목록 안에서는 `const N: usize` 조차 항목 키워드가 아니라 테스트 전용 매개변수다.
    let is_item_kw = !in_generic_params && is_top_item_keyword(tokens[j]) && !is_const_block;

    // `let` 구문과 `const` 상수 선언(`const fn`/`const { ... }` 제외) 등은 반드시 최상위 `;` 에서 끝난다.
    let must_end_with_semi = !in_generic_params
        && match tokens[j] {
            Tok::Ident("use") | Tok::Ident("type") | Tok::Ident("static") | Tok::Ident("let") => {
                true
            }
            Tok::Ident("extern") if tokens.get(j + 1) == Some(&Tok::Ident("crate")) => true,
            Tok::Ident("const") => {
                let next = tokens.get(j + 1).copied();
                !matches!(
                    next,
                    Some(Tok::Ident("fn"))
                        | Some(Tok::Ident("unsafe"))
                        | Some(Tok::Ident("async"))
                        | Some(Tok::Ident("extern"))
                        | Some(Tok::Punct("{"))
                )
            }
            _ => false,
        };
    let is_macro_rules = tokens[j] == Tok::Ident("macro_rules");

    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;
    let mut angle = 0i32;
    let is_type_alias = tokens[j] == Tok::Ident("type");
    let mut in_expr = false;
    let mut k = j;
    while k < tokens.len() {
        match tokens[k] {
            Tok::Punct("(") => paren += 1,
            Tok::Punct(")") => {
                if paren == 0
                    && bracket == 0
                    && brace == 0
                    && angle == 0
                    && !must_end_with_semi
                    && !is_item_kw
                {
                    // 후행 쉼표 없이 닫는 소괄호 직전에 끝나는 함수 매개변수·튜플 필드:
                    // 바깥 `)` 는 소비하지 않고 반환한다.
                    return Ok(k);
                }
                paren -= 1;
                if paren < 0 {
                    return Err(());
                }
            }
            Tok::Punct("[") => bracket += 1,
            Tok::Punct("]") => {
                if bracket == 0
                    && paren == 0
                    && brace == 0
                    && angle == 0
                    && !must_end_with_semi
                    && !is_item_kw
                {
                    return Ok(k);
                }
                bracket -= 1;
                if bracket < 0 {
                    return Err(());
                }
            }
            Tok::Punct("{") => {
                brace += 1;
            }
            Tok::Punct("}") => {
                if brace == 0
                    && paren == 0
                    && bracket == 0
                    && angle == 0
                    && !must_end_with_semi
                    && !is_item_kw
                {
                    // 후행 쉼표 없이 닫는 중괄호 직전에 끝나는 구조체 필드·열거형 변형·매치 암:
                    // 바깥 컨테이너의 `}` 는 소비하지 않고 반환한다.
                    return Ok(k);
                }
                brace -= 1;
                if brace < 0 {
                    return Err(());
                }
                if !must_end_with_semi && brace == 0 && paren == 0 && bracket == 0 && angle == 0 {
                    if is_macro_rules && tokens.get(k + 1) == Some(&Tok::Punct(";")) {
                        return Ok(k + 2);
                    }
                    if !is_item_kw {
                        if matches!(
                            tokens.get(k + 1),
                            Some(
                                Tok::Ident("else" | "as")
                                    | Tok::Punct(
                                        "."
                                            | "?"
                                            | "=>"
                                            | "+"
                                            | "/"
                                            | "%"
                                            | "^"
                                            | "=="
                                            | "!="
                                            | "<="
                                            | ">="
                                            | ">"
                                            | ">>"
                                            | "+="
                                            | "-="
                                            | "*="
                                            | "/="
                                            | "%="
                                            | "&="
                                            | "|="
                                            | "^="
                                            | "<<="
                                            | ">>="
                                    )
                            )
                        ) {
                            in_expr = true;
                            k += 1;
                            continue;
                        }
                        if tokens.get(k + 1) == Some(&Tok::Punct(",")) {
                            return Ok(k + 2);
                        }
                    }
                    return Ok(k + 1);
                }
            }
            Tok::Ident("if" | "while" | "match" | "loop" | "return" | "break")
                if !is_item_kw && paren == 0 && bracket == 0 && brace == 0 && angle == 0 =>
            {
                in_expr = true;
            }
            Tok::Punct("=>") if paren == 0 && bracket == 0 && brace == 0 => {
                angle = 0;
                in_expr = true;
            }
            Tok::Punct("=")
                if !is_type_alias
                    && !in_generic_params
                    && paren == 0
                    && bracket == 0
                    && brace == 0
                    && angle == 0 =>
            {
                in_expr = true;
            }
            Tok::Punct("<")
                if paren == 0
                    && bracket == 0
                    && brace == 0
                    && (!in_expr
                        || angle > 0
                        || (k > j && tokens.get(k - 1) == Some(&Tok::Punct("::")))) =>
            {
                angle += 1;
            }
            Tok::Punct("<<")
                if paren == 0
                    && bracket == 0
                    && brace == 0
                    && (!in_expr
                        || angle > 0
                        || (k > j && tokens.get(k - 1) == Some(&Tok::Punct("::")))) =>
            {
                angle += 2;
            }
            Tok::Punct(">") if paren == 0 && bracket == 0 && brace == 0 => {
                if angle > 0 {
                    angle -= 1;
                } else if in_generic_params {
                    // 제네릭 매개변수 목록을 닫는 짝 없는 `>`: 테스트 전용 매개변수는 여기서 끝나고
                    // 뒤따르는 프로덕션 본문(`{ ... }` 등)은 소비하지 않고 반환한다.
                    return Ok(k + 1);
                }
            }
            Tok::Punct(">>") if paren == 0 && bracket == 0 && brace == 0 => {
                if angle >= 2 {
                    angle -= 2;
                } else if in_generic_params {
                    // `T = Vec<u8>>` 처럼 내부 제네릭 인수와 매개변수 목록의 `>` 가 한 `>>` 토큰으로
                    // 뭉친 경우: 두 닫힘을 모두 넘겨 매개변수 목록 끝으로 반환한다.
                    return Ok(k + 1);
                } else {
                    angle = (angle - 2).max(0);
                }
            }
            Tok::Punct(",")
                if !is_item_kw && paren == 0 && bracket == 0 && brace == 0 && angle == 0 =>
            {
                return Ok(k + 1);
            }
            Tok::Punct(";") if paren == 0 && bracket == 0 && brace == 0 => {
                return Ok(k + 1);
            }
            _ => {}
        }
        k += 1;
    }
    Err(())
}

/// 외부 의존성 없는 표준 FIPS 180-4 SHA-256 구현 (`build.rs` 전용).
struct Sha256State {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256State {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(h: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (dst, chunk) in w[..16].iter_mut().zip(block.as_chunks::<4>().0) {
            *dst = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for (&wi, &ki) in w.iter().zip(Self::K.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ki)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = 64 - self.buf_len;
            if data.len() < need {
                self.buf[self.buf_len..self.buf_len + data.len()].copy_from_slice(data);
                self.buf_len += data.len();
                return;
            }
            self.buf[self.buf_len..64].copy_from_slice(&data[..need]);
            let block = self.buf;
            Self::compress(&mut self.h, &block);
            self.buf_len = 0;
            data = &data[need..];
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.h, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            Self::compress(&mut self.h, &block);
            self.buf_len = 0;
        }
        for b in &mut self.buf[self.buf_len..56] {
            *b = 0;
        }
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        Self::compress(&mut self.h, &block);

        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for word in self.h {
            for byte in word.to_be_bytes() {
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
        out
    }
}
