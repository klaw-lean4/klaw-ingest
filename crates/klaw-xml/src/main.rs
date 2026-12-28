//! klaw-xml CLI:
//!   - `klaw-xml parse [--ctx] [--strict] [--doc KIND] [--part K/N] [--jobs N] [--allow-errors] [--list FILE] FILE...`
//!   - `klaw-xml emit-ast [--corpus KIND] [--ctx] [--strict] [--doc KIND] [--part K/N] [--as-of YYYY-MM-DD] [--jobs N] [--allow-errors] [--list FILE] --out FILE|- FILE...`
//!   - `klaw-xml verify-ast FILE|-`
//!
//! `parse` 모드는 기존 파이프라인 호환성을 위해 파일마다 한 줄 JSON(`ParseRow`)을 `serde::Serialize`로 방출한다.
//! `emit-ast` / `verify-ast` 모드는 `klaw-spec@v0.1.0` 정규 `klaw.spec.v1.ast` 스트림을 원자적으로 방출·검증한다.

use klaw_spec::{AstUnit, CalendarDate, Conservation, CorpusKind};
use klaw_xml::ast_v1::{
    emit_ast_v1_stream, law_to_ast_v1_with_as_of, parse_corpus_kind, verify_ast_v1_reader,
    verify_ast_v1_stream, write_ast_v1_writer,
};
use klaw_xml::kdocs::parse_doc_xml_report;
use klaw_xml::{kdocs, parse_law_xml_report, write_py_json, Law, Repairs};
use rayon::prelude::*;
use serde::Serialize;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

const WINDOW: usize = 256;
/// 스레드 수 상한. 이보다 크면 실수(또는 장난)로 보고 거부한다.
const MAX_JOBS: usize = 1024;

fn usage() -> ! {
    eprintln!(
        "usage:\n  klaw-xml --cache-sig\n  klaw-xml parse [--ctx] [--strict] [--doc KIND] [--part K/N] [--jobs N] [--allow-errors] [--list FILE] FILE...\n  klaw-xml emit-ast [--corpus KIND] [--ctx] [--strict] [--doc KIND] [--part K/N] [--as-of YYYY-MM-DD] [--jobs N] [--allow-errors] [--list FILE] --out FILE|- FILE...\n  klaw-xml verify-ast FILE|-"
    );
    std::process::exit(2);
}

fn usage_msg(msg: &str) -> ! {
    eprintln!("klaw-xml: {msg}");
    usage();
}

/// 받은 입력 하나. 읽을 수 없는 경로도 조용히 빠뜨리지 않고 오류 줄로 낸다.
enum Input {
    Path(String),
    Bad(String, &'static str),
}

#[derive(Serialize)]
struct ParseRow<'a> {
    file: &'a str,
    law: Option<&'a Law>,
    err: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repairs: Option<Repairs>,
}

fn encode_parse_row(row: &ParseRow<'_>) -> String {
    let mut s = String::new();
    write_py_json(&mut s, row);
    s.push('\n');
    s
}

fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(x), Ok(y)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            if x.dev() == y.dev() && x.ino() == y.ino() {
                return true;
            }
        }
    }
    if let (Ok(x), Ok(y)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return x == y;
    }
    normalize_path(a) == normalize_path(b)
}

fn normalize_path(p: &Path) -> PathBuf {
    let parent = match p.parent() {
        Some(x) if !x.as_os_str().is_empty() => x,
        _ => Path::new("."),
    };
    let base = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    match p.file_name() {
        Some(f) => base.join(f),
        None => base,
    }
}

fn main() {
    let mut args = std::env::args_os().skip(1);
    let cmd = args.next().and_then(|a| a.into_string().ok());
    match cmd.as_deref() {
        Some("--cache-sig") => {
            if args.next().is_some() {
                usage_msg("--cache-sig takes no extra arguments");
            }
            println!(
                "{{\"schema\":1,\"bin\":\"klaw-xml\",\"code_sem_hash\":\"{}\"}}",
                env!("KLAW_XML_CODE_SEM_HASH")
            );
        }
        Some("parse") => cmd_parse(args),
        Some("emit-ast") => cmd_emit_ast(args),
        Some("verify-ast") => cmd_verify_ast(args),
        _ => usage(),
    }
}

fn cmd_parse(mut args: impl Iterator<Item = std::ffi::OsString>) {
    let mut strict = false;
    let mut ctx = false;
    let mut doc: Option<String> = None;
    let mut part: Option<(i64, i64)> = None;
    let mut jobs: Option<usize> = None;
    let mut allow_errors = false;
    let mut files: Vec<Input> = Vec::new();
    while let Some(a) = args.next() {
        let a = match a.into_string() {
            Ok(s) => s,
            Err(os) => {
                files.push(Input::Bad(
                    os.to_string_lossy().into_owned(),
                    "invalid UTF-8 in path",
                ));
                continue;
            }
        };
        match a.as_str() {
            "--ctx" => {
                if ctx {
                    usage_msg("--ctx given twice");
                }
                ctx = true;
            }
            "--allow-errors" => {
                if allow_errors {
                    usage_msg("--allow-errors given twice");
                }
                allow_errors = true;
            }
            "--strict" => {
                if strict {
                    usage_msg("--strict given twice");
                }
                strict = true;
            }
            "--doc" => {
                if doc.is_some() {
                    usage_msg("--doc given twice");
                }
                let v = args
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .unwrap_or_else(|| usage());
                if !kdocs::is_valid_doc(&v) {
                    eprintln!(
                        "unknown --doc kind: {} (expected one of: {})",
                        v,
                        kdocs::KINDS.join(", ")
                    );
                    std::process::exit(2);
                }
                doc = Some(v);
            }
            "--part" => {
                if part.is_some() {
                    usage_msg("--part given twice");
                }
                let v = args
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .unwrap_or_else(|| usage());
                let (k, n) = v.split_once('/').unwrap_or_else(|| usage());
                let k = k.parse::<i64>().unwrap_or_else(|_| usage());
                let n = n.parse::<i64>().unwrap_or_else(|_| usage());
                if n <= 0 || k < 0 || k >= n {
                    eprintln!("invalid --part {k}/{n}: expected 0 <= K < N and N > 0");
                    std::process::exit(2);
                }
                part = Some((k, n));
            }
            "--jobs" => {
                if jobs.is_some() {
                    usage_msg("--jobs given twice");
                }
                let v = args
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .unwrap_or_else(|| usage());
                let n: usize = v.parse().unwrap_or_else(|_| {
                    eprintln!("invalid --jobs {v}: expected an integer 1..={MAX_JOBS}");
                    std::process::exit(2)
                });
                if n == 0 || n > MAX_JOBS {
                    eprintln!("invalid --jobs {n}: expected an integer 1..={MAX_JOBS}");
                    std::process::exit(2);
                }
                jobs = Some(n);
            }
            "--list" => {
                let p = args
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .unwrap_or_else(|| usage());
                let rd: Box<dyn BufRead> = if p == "-" {
                    Box::new(BufReader::new(std::io::stdin()))
                } else {
                    Box::new(BufReader::new(
                        std::fs::File::open(&p).unwrap_or_else(|e| {
                            eprintln!("{}: {}", p, e);
                            std::process::exit(2);
                        }),
                    ))
                };
                read_list(rd, &mut files);
            }
            "--" => {
                for a in args.by_ref() {
                    match a.into_string() {
                        Ok(s) => files.push(Input::Path(s)),
                        Err(os) => files.push(Input::Bad(
                            os.to_string_lossy().into_owned(),
                            "invalid UTF-8 in path",
                        )),
                    }
                }
            }
            _ if a.starts_with("--") => usage(),
            _ => files.push(Input::Path(a)),
        }
    }
    if doc.is_some() && (ctx || part.is_some() || strict) {
        eprintln!("--doc cannot be combined with --ctx, --part, or --strict");
        std::process::exit(2);
    }
    if files.is_empty() {
        eprintln!("klaw-xml: no input files (give FILE... or --list FILE)");
        std::process::exit(2);
    }
    let pool = rayon::ThreadPoolBuilder::new()
        // 상한(1024) 안의 깊은 문서도 debug 프로파일에서 스택이 넘치지 않게(#15 validNB)
        .stack_size(64 << 20)
        .num_threads(jobs.unwrap_or(0))
        .build()
        .unwrap_or_else(|e| {
            eprintln!("klaw-xml: cannot build a thread pool: {e}");
            std::process::exit(2);
        });
    let stdout = std::io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    let mut failed = 0usize;
    for win in files.chunks(WINDOW) {
        let lines: Vec<(String, bool)> = pool.install(|| {
            win.par_iter()
                .map(|f| match f {
                    Input::Bad(name, why) => {
                        let row = ParseRow {
                            file: name,
                            law: None,
                            err: Some(why),
                            repairs: None,
                        };
                        (encode_parse_row(&row), true)
                    }
                    Input::Path(f) => one_file(f, doc.as_deref(), ctx, part, strict),
                })
                .collect()
        });
        let mut write_err = None;
        for (l, bad) in lines {
            if bad {
                failed += 1;
            }
            if let Err(e) = out.write_all(l.as_bytes()) {
                write_err = Some(e);
                break;
            }
        }
        if write_err.is_none() {
            write_err = out.flush().err();
        }
        if let Some(e) = write_err {
            eprintln!("klaw-xml: cannot write to stdout: {e}");
            std::process::exit(1);
        }
    }
    if failed > 0 {
        eprintln!("klaw-xml: {failed} of {} input(s) failed", files.len());
        if !allow_errors {
            std::process::exit(1);
        }
    }
}

fn cmd_emit_ast(mut args: impl Iterator<Item = std::ffi::OsString>) {
    let mut strict = false;
    let mut ctx = false;
    let mut doc: Option<String> = None;
    let mut part: Option<(i64, i64)> = None;
    let mut as_of: Option<CalendarDate> = None;
    let mut corpus_hint: Option<CorpusKind> = None;
    let mut jobs: Option<usize> = None;
    let mut allow_errors = false;
    let mut out_raw: Option<String> = None;
    let mut files: Vec<Input> = Vec::new();
    let mut list_paths: Vec<String> = Vec::new();

    while let Some(a) = args.next() {
        let a = match a.into_string() {
            Ok(s) => s,
            Err(os) => {
                files.push(Input::Bad(
                    os.to_string_lossy().into_owned(),
                    "invalid UTF-8 in path",
                ));
                continue;
            }
        };
        match a.as_str() {
            "--ctx" => {
                if ctx {
                    usage_msg("--ctx given twice");
                }
                ctx = true;
            }
            "--strict" => {
                if strict {
                    usage_msg("--strict given twice");
                }
                strict = true;
            }
            "--allow-errors" => {
                if allow_errors {
                    usage_msg("--allow-errors given twice");
                }
                allow_errors = true;
            }
            "--corpus" => {
                if corpus_hint.is_some() {
                    usage_msg("--corpus given twice");
                }
                let v = args
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .unwrap_or_else(|| usage());
                corpus_hint = Some(parse_corpus_kind(&v).unwrap_or_else(|e| usage_msg(&e)));
            }
            "--doc" => {
                if doc.is_some() {
                    usage_msg("--doc given twice");
                }
                let v = args
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .unwrap_or_else(|| usage());
                if !kdocs::is_valid_doc(&v) {
                    eprintln!(
                        "unknown --doc kind: {} (expected one of: {})",
                        v,
                        kdocs::KINDS.join(", ")
                    );
                    std::process::exit(2);
                }
                doc = Some(v);
            }
            "--part" => {
                if part.is_some() {
                    usage_msg("--part given twice");
                }
                let v = args
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .unwrap_or_else(|| usage());
                let (k, n) = v.split_once('/').unwrap_or_else(|| usage());
                let k = k.parse::<i64>().unwrap_or_else(|_| usage());
                let n = n.parse::<i64>().unwrap_or_else(|_| usage());
                if n <= 0 || k < 0 || k >= n {
                    eprintln!("invalid --part {k}/{n}: expected 0 <= K < N and N > 0");
                    std::process::exit(2);
                }
                part = Some((k, n));
            }
            "--as-of" => {
                if as_of.is_some() {
                    usage_msg("--as-of given twice");
                }
                let v = args
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .unwrap_or_else(|| usage());
                let dt = CalendarDate::parse(v.trim()).unwrap_or_else(|e| {
                    eprintln!("invalid --as-of {v}: {e}");
                    std::process::exit(2);
                });
                as_of = Some(dt);
            }
            "--jobs" => {
                if jobs.is_some() {
                    usage_msg("--jobs given twice");
                }
                let v = args
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .unwrap_or_else(|| usage());
                let n: usize = v.parse().unwrap_or_else(|_| {
                    eprintln!("invalid --jobs {v}: expected an integer 1..={MAX_JOBS}");
                    std::process::exit(2)
                });
                if n == 0 || n > MAX_JOBS {
                    eprintln!("invalid --jobs {n}: expected an integer 1..={MAX_JOBS}");
                    std::process::exit(2);
                }
                jobs = Some(n);
            }
            "--out" => {
                if out_raw.is_some() {
                    usage_msg("--out given twice");
                }
                let v = args
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .unwrap_or_else(|| usage());
                if v.trim().is_empty() {
                    usage_msg("--out cannot be empty");
                }
                out_raw = Some(v);
            }
            "--list" => {
                let p = args
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .unwrap_or_else(|| usage());
                let rd: Box<dyn BufRead> = if p == "-" {
                    Box::new(BufReader::new(std::io::stdin()))
                } else {
                    Box::new(BufReader::new(
                        std::fs::File::open(&p).unwrap_or_else(|e| {
                            eprintln!("{}: {}", p, e);
                            std::process::exit(2);
                        }),
                    ))
                };
                if p != "-" { list_paths.push(p.clone()); }
                read_list(rd, &mut files);
            }
            "--" => {
                for a in args.by_ref() {
                    match a.into_string() {
                        Ok(s) => files.push(Input::Path(s)),
                        Err(os) => files.push(Input::Bad(
                            os.to_string_lossy().into_owned(),
                            "invalid UTF-8 in path",
                        )),
                    }
                }
            }
            _ if a.starts_with("--") => usage(),
            _ => files.push(Input::Path(a)),
        }
    }

    let Some(out_raw) = out_raw else {
        usage_msg("--out FILE|- is required for emit-ast");
    };
    if doc.is_some() && (ctx || part.is_some() || strict) {
        eprintln!("--doc cannot be combined with --ctx, --part, or --strict");
        std::process::exit(2);
    }
    if files.is_empty() {
        eprintln!("klaw-xml: no input files (give FILE... or --list FILE)");
        std::process::exit(2);
    }
    if out_raw != "-" {
        let out_path = Path::new(&out_raw);
        for inp in &files {
            if let Input::Path(p) = inp {
                if same_path(Path::new(p), out_path) {
                    usage_msg("--out cannot point to an input XML file");
                }
            }
        }
        for p in &list_paths {
            if same_path(Path::new(p), out_path) {
                usage_msg("--out cannot point to the --list file");
            }
        }
    }

    let pool = rayon::ThreadPoolBuilder::new()
        // 상한(1024) 안의 깊은 문서도 debug 프로파일에서 스택이 넘치지 않게(#15 validNB)
        .stack_size(64 << 20)
        .num_threads(jobs.unwrap_or(0))
        .build()
        .unwrap_or_else(|e| {
            eprintln!("klaw-xml: cannot build a thread pool: {e}");
            std::process::exit(2);
        });

    enum FileOutcome {
        Units(Vec<AstUnit>),
        Skipped,
        Failed(String),
    }

    let mut all_units: Vec<AstUnit> = Vec::new();
    let mut ok_files: u64 = 0;
    let mut skipped_files: u64 = 0;
    let mut failed_files: u64 = 0;

    for win in files.chunks(WINDOW) {
        let outcomes: Vec<FileOutcome> = pool.install(|| {
            win.par_iter()
                .map(|inp| match inp {
                    Input::Bad(name, why) => FileOutcome::Failed(format!("{name}: {why}")),
                    Input::Path(f) => {
                        let parsed_law: Result<Option<Law>, String> =
                            if let Some(d) = doc.as_deref() {
                                parse_doc_xml_report(f, d)
                                    .map(|(l, _)| l)
                                    .map_err(|e| e.message)
                            } else {
                                parse_law_xml_report(f, ctx, part, strict)
                                    .map(|p| Some(p.law))
                                    .map_err(|e| e.message)
                            };
                        match parsed_law {
                            Err(e) => FileOutcome::Failed(format!("{f}: {e}")),
                            Ok(None) => FileOutcome::Skipped,
                            Ok(Some(law)) => {
                                match law_to_ast_v1_with_as_of(&law, corpus_hint, as_of) {
                                    Ok(doc_ast) if doc_ast.units.is_empty() => FileOutcome::Skipped,
                                    Ok(doc_ast) => FileOutcome::Units(doc_ast.units),
                                    Err(e) => FileOutcome::Failed(format!("{f}: {e}")),
                                }
                            }
                        }
                    }
                })
                .collect()
        });
        for o in outcomes {
            match o {
                FileOutcome::Units(u) => {
                    ok_files += 1;
                    all_units.extend(u);
                }
                FileOutcome::Skipped => {
                    skipped_files += 1;
                }
                FileOutcome::Failed(msg) => {
                    failed_files += 1;
                    eprintln!("klaw-xml emit-ast error: {msg}");
                }
            }
        }
    }

    let conservation = Conservation {
        input: files.len() as u64,
        ok: ok_files,
        failed: failed_files,
        skipped: skipped_files,
    };

    if failed_files > 0 && !allow_errors {
        eprintln!(
            "klaw-xml emit-ast: {failed_files} of {} input(s) failed",
            files.len()
        );
        std::process::exit(1);
    }

    if out_raw == "-" {
        let stdout = std::io::stdout();
        let mut out = BufWriter::new(stdout.lock());
        match write_ast_v1_writer(&mut out, &all_units, &conservation) {
            Ok(hdr) => {
                eprintln!(
                    "EMIT_AST_OK rows={} input={} ok={} failed={} skipped={}",
                    hdr.expected_rows,
                    conservation.input,
                    conservation.ok,
                    conservation.failed,
                    conservation.skipped
                );
            }
            Err(e) => {
                eprintln!("klaw-xml emit-ast: {e}");
                std::process::exit(1);
            }
        }
    } else {
        match emit_ast_v1_stream(Path::new(&out_raw), &all_units, &conservation) {
            Ok(hdr) => {
                println!(
                    "EMIT_AST_OK rows={} input={} ok={} failed={} skipped={}",
                    hdr.expected_rows,
                    conservation.input,
                    conservation.ok,
                    conservation.failed,
                    conservation.skipped
                );
            }
            Err(e) => {
                eprintln!("klaw-xml emit-ast: {e}");
                std::process::exit(1);
            }
        }
    }
}

fn cmd_verify_ast(mut args: impl Iterator<Item = std::ffi::OsString>) {
    let Some(path_os) = args.next() else {
        usage_msg("verify-ast requires a single FILE|- argument");
    };
    if args.next().is_some() {
        usage_msg("verify-ast takes exactly one FILE|- argument");
    }
    let res = if path_os == std::ffi::OsStr::new("-") {
        verify_ast_v1_reader(BufReader::new(std::io::stdin()))
    } else {
        verify_ast_v1_stream(&PathBuf::from(path_os))
    };
    match res {
        Ok((hdr, units)) => {
            println!(
                "VERIFY_AST_OK schema={} producer={} rows={}",
                hdr.schema_id,
                hdr.producer,
                units.len()
            );
        }
        Err(e) => {
            eprintln!("klaw-xml verify-ast: {e}");
            std::process::exit(1);
        }
    }
}

/// 목록 파일: 첫 줄의 UTF-8 BOM 을 떼고, 공백뿐인 줄은 건너뛰고, 비UTF-8 줄은 오류 입력으로 받는다.
fn read_list(mut rd: Box<dyn BufRead>, files: &mut Vec<Input>) {
    let mut buf: Vec<u8> = Vec::new();
    let mut first = true;
    loop {
        buf.clear();
        match rd.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                eprintln!("klaw-xml: cannot read the list: {e}");
                std::process::exit(2);
            }
        }
        let mut line = buf.as_slice();
        if first {
            first = false;
            if let Some(rest) = line.strip_prefix(b"\xEF\xBB\xBF") {
                line = rest;
            }
        }
        if line.ends_with(b"\n") {
            line = &line[..line.len() - 1];
        }
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        match std::str::from_utf8(line) {
            Ok(t) if t.trim().is_empty() => continue,
            Ok(t) => files.push(Input::Path(t.to_string())),
            Err(_) => files.push(Input::Bad(
                String::from_utf8_lossy(line).into_owned(),
                "invalid UTF-8 in path",
            )),
        }
    }
}

fn one_file(
    f: &str,
    doc: Option<&str>,
    ctx: bool,
    part: Option<(i64, i64)>,
    strict: bool,
) -> (String, bool) {
    let (law_opt, err_opt, repairs): (Option<Law>, Option<String>, Repairs) = if let Some(d) = doc {
        match parse_doc_xml_report(f, d) {
            Ok((law, rep)) => (law, None, rep),
            Err(e) => (None, Some(e.message), e.repairs),
        }
    } else {
        match parse_law_xml_report(f, ctx, part, strict) {
            Ok(p) => (Some(p.law), None, p.repairs),
            Err(e) => (None, Some(e.message), e.repairs),
        }
    };
    let failed = err_opt.is_some();
    let row = ParseRow {
        file: f,
        law: law_opt.as_ref(),
        err: err_opt.as_deref(),
        repairs: (!repairs.is_empty()).then_some(repairs),
    };
    (encode_parse_row(&row), failed)
}

#[cfg(test)]
#[path = "../../buildsig.rs"]
mod buildsig_for_test;

#[cfg(test)]
mod cache_sig_tests {
    use super::buildsig_for_test as buildsig;

    #[test]
    fn inv10_code_sem_hash_env_format() {
        let h = env!("KLAW_XML_CODE_SEM_HASH");
        assert!(h.starts_with("KLW_CODE_"), "unexpected prefix: {h}");
        assert_eq!(h.len(), "KLW_CODE_".len() + 32, "unexpected length: {h}");
    }

    #[test]
    fn inv10_normalized_token_hash_positive_and_negative() {
        let base = r###"
pub fn parse_tag(s: &str) -> &str {
    // original comment
    let raw = r#"<law attr="1">ok</law>"#;
    let _ = raw;
    s
}
#[cfg(test)]
mod tests {
    #[test]
    fn t1() { assert_eq!(1, 1); }
}
"###;

        // 음성 대조: 주석 추가, 공백/개행 변경, #[cfg(test)] 블록 수정은 해시 불변
        let cosmetic = r###"
/* block /* nested */ comment */
pub   fn   parse_tag ( s : &str ) -> &str {
    // different comment
    let raw = r#"<law attr="1">ok</law>"#;
    let _ = raw;

    s
}
#[cfg(test)]
mod tests {
    #[test]
    fn t1() { assert_eq!(2, 2); }
    #[test]
    fn t2() { assert_eq!(3, 3); }
}
"###;
        let h_base = buildsig::hash_normalized_str(base);
        let h_cosmetic = buildsig::hash_normalized_str(cosmetic);
        assert_eq!(h_base, h_cosmetic, "comment/ws/cfg(test) must not alter code_sem_hash");

        // 양성 대조 1: 실행 코드 토큰 변경
        let token_changed = base.replace("let _ = raw;", "let _ = s;");
        assert_ne!(
            h_base,
            buildsig::hash_normalized_str(&token_changed),
            "code token change must alter code_sem_hash"
        );

        // 양성 대조 2: 원시 문자열(r#"..."#) 리터럴 1글자 변경
        let raw_changed = base.replace("ok</law>", "oK</law>");
        assert_ne!(
            h_base,
            buildsig::hash_normalized_str(&raw_changed),
            "raw string literal change must alter code_sem_hash"
        );
    }

    #[test]
    fn stage0_repro_cfg_test_const_brace_and_token_boundary() {
        // 반례 1: #[cfg(test)] 아이템 헤더 문자열 리터럴 안의 '{' 가 후속 프로덕션 코드를 삼키면 안 됨
        let prod_v1 = r#"
#[cfg(test)]
const TEST_BRACE: &str = "{";
pub fn prod_logic() -> u8 { 1 }
"#;
        let prod_v2 = r#"
#[cfg(test)]
const TEST_BRACE: &str = "{";
pub fn prod_logic() -> u8 { 2 }
"#;
        assert_ne!(
            buildsig::hash_normalized_str(prod_v1),
            buildsig::hash_normalized_str(prod_v2),
            "production code after #[cfg(test)] const with brace literal must alter code_sem_hash"
        );

        // 반례 2: 구두점 토큰 경계 접힘 금지 (`a && b` vs `a & &b`)
        let tok_a = "pub fn f(a: bool, b: bool) -> bool { a && b }";
        let tok_b = "pub fn f(a: bool, b: bool) -> bool { a & &b }";
        assert_ne!(
            buildsig::hash_normalized_str(tok_a),
            buildsig::hash_normalized_str(tok_b),
            "distinct operator token sequences (`&&` vs `& &`) must not collide"
        );

        // 추가 변이: #[cfg(test)] const 내 세미콜론·배열 타입 [u8; N]·#[cfg(all(test, unix))] 는 테스트 전용이라 불변이어야 함
        let t_semi_1 = "#[cfg(test)] const S: &str = \";alpha\"; pub fn g() -> u8 { 7 }";
        let t_semi_2 = "#[cfg(test)] const S: &str = \";beta\"; pub fn g() -> u8 { 7 }";
        assert_eq!(buildsig::hash_normalized_str(t_semi_1), buildsig::hash_normalized_str(t_semi_2));

        let t_arr_1 = "#[cfg(test)] type A = [u8; 3]; pub fn g() -> u8 { 7 }";
        let t_arr_2 = "#[cfg(test)] type A = [u8; 4]; pub fn g() -> u8 { 7 }";
        assert_eq!(buildsig::hash_normalized_str(t_arr_1), buildsig::hash_normalized_str(t_arr_2));

        let t_all_1 = "#[cfg(all(test, unix))] mod ut { fn x() { let _ = 1; } } pub fn g() -> u8 { 7 }";
        let t_all_2 = "#[cfg(all(test, unix))] mod ut { fn x() { let _ = 2; } } pub fn g() -> u8 { 7 }";
        assert_eq!(buildsig::hash_normalized_str(t_all_1), buildsig::hash_normalized_str(t_all_2));

        // 추가 변이: 비어 있거나 없는 src 디렉터리는 침묵 통과 대신 패닉해야 함
        let empty_crate = std::env::temp_dir().join(format!("klaw_xml_empty_crate_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&empty_crate);
        std::fs::create_dir_all(empty_crate.join("src")).unwrap();
        let panic_res = std::panic::catch_unwind(|| buildsig::compute_crate_code_sem_hash(&empty_crate));
        let _ = std::fs::remove_dir_all(&empty_crate);
        assert!(panic_res.is_err(), "empty src/ directory must panic in buildsig");
    }

    #[test]
    fn inv10_workspace_root_manifest_and_toolchain_closure() {
        let ws = std::env::temp_dir().join(format!("klaw_xml_ws_closure_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let crate_dir = ws.join("crates/demo");
        std::fs::create_dir_all(crate_dir.join("src")).unwrap();
        std::fs::write(crate_dir.join("src/lib.rs"), "pub fn f() -> u32 { 42 }\n").unwrap();
        std::fs::write(
            crate_dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies]\nserde_json.workspace = true\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nserde_json = { version = \"1\", features = [\"raw_value\"] }\n[profile.release]\noverflow-checks = true\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.100.1\"\n",
        )
        .unwrap();

        std::fs::write(
            ws.join("Cargo.lock"),
            "version = 4\n[[package]]\nname = \"serde_json\"\nversion = \"1.0.140\"\n",
        )
        .unwrap();

        let h0 = buildsig::compute_crate_code_sem_hash(&crate_dir);

        // 음성 대조: 루트 Cargo.toml 주석·빈 줄 변경은 해시 불변
        std::fs::write(
            ws.join("Cargo.toml"),
            "# comment\n\n[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nserde_json = { version = \"1\", features = [\"raw_value\"] }\n[profile.release]\noverflow-checks = true\n",
        )
        .unwrap();
        assert_eq!(
            h0,
            buildsig::compute_crate_code_sem_hash(&crate_dir),
            "comment/blank-line edits in root Cargo.toml must not alter code_sem_hash"
        );

        // 양성 대조 1: 루트 [workspace.dependencies] 피처 변경 시 해시 회전
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\nserde_json = \"1\"\n[profile.release]\noverflow-checks = true\n",
        )
        .unwrap();
        let h_dep = buildsig::compute_crate_code_sem_hash(&crate_dir);
        assert_ne!(
            h0, h_dep,
            "root [workspace.dependencies] feature change must rotate code_sem_hash"
        );

        // 양성 대조 2: rust-toolchain.toml 채널 변경 시 해시 회전
        std::fs::write(
            ws.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.101.0\"\n",
        )
        .unwrap();
        let h_tc = buildsig::compute_crate_code_sem_hash(&crate_dir);
        assert_ne!(
            h_dep, h_tc,
            "root rust-toolchain.toml channel change must rotate code_sem_hash"
        );

        // 음성 대조: Cargo.lock 주석 변경은 해시 불변
        std::fs::write(
            ws.join("Cargo.lock"),
            "# generated\nversion = 4\n[[package]]\nname = \"serde_json\"\nversion = \"1.0.140\"\n",
        )
        .unwrap();
        assert_eq!(
            h_tc,
            buildsig::compute_crate_code_sem_hash(&crate_dir),
            "comment edits in Cargo.lock must not alter code_sem_hash"
        );

        // 양성 대조 3: Cargo.lock만 바뀌는 의존성 범프 시 해시 회전 (#22 과소무효화 방지)
        std::fs::write(
            ws.join("Cargo.lock"),
            "version = 4\n[[package]]\nname = \"serde_json\"\nversion = \"1.0.141\"\n",
        )
        .unwrap();
        assert_ne!(
            h_tc,
            buildsig::compute_crate_code_sem_hash(&crate_dir),
            "lock-only dependency bump must rotate code_sem_hash"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn inv10_escaped_single_quote_char_literal_does_not_swallow_prod_code() {
        let v1 = "pub mod m {\n #[cfg(test)]\n fn t() { let _ = ('\\'','{'); let _ = b'\\''; }\n pub fn prod() -> u8 { 1 }\n}\n";
        let v2 = "pub mod m {\n #[cfg(test)]\n fn t() { let _ = ('\\'','{'); let _ = b'\\''; }\n pub fn prod() -> u8 { 99 }\n}\n";
        let v1_t = "pub mod m {\n #[cfg(test)]\n fn t() { let _ = ('\\'','{'); let _ = (b'\\'', 7); }\n pub fn prod() -> u8 { 1 }\n}\n";
        assert_ne!(buildsig::hash_normalized_str(v1), buildsig::hash_normalized_str(v2));
        assert_eq!(buildsig::hash_normalized_str(v1), buildsig::hash_normalized_str(v1_t));
    }

    #[test]
    fn inv10_toml_multiline_inline_comment_and_lock_closure_controls() {
        let ws = std::env::temp_dir().join(format!("klaw_xml_tl_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let cdir = ws.join("crates/demo");
        std::fs::create_dir_all(cdir.join("src")).unwrap();
        std::fs::write(cdir.join("src/lib.rs"), "pub fn f() -> u8 { 1 }\n").unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
        let lk = "version = 4\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\ndependencies = [\"serde_json\", \"klaw-spec\"]\n[[package]]\nname = \"serde_json\"\nversion = \"1.0.140\"\n[[package]]\nname = \"klaw-spec\"\nversion = \"0.1.0\"\nsource = \"git+https://github.com/klaw-lean4/klaw-spec.git?tag=v0.1.1#1111\"\n[[package]]\nname = \"reqwest\"\nversion = \"0.12.0\"\n";
        std::fs::write(ws.join("Cargo.lock"), lk).unwrap();
        std::fs::write(cdir.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\ndescription = \"\"\"\n# alpha\n  hi\n\"\"\"\n").unwrap();
        let h1 = buildsig::compute_crate_code_sem_hash(&cdir);
        std::fs::write(cdir.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\ndescription = \"\"\"\n# beta\nhi\n\"\"\"\n").unwrap();
        let h2 = buildsig::compute_crate_code_sem_hash(&cdir);
        assert_ne!(h1, h2, "multiline TOML string edit must rotate");
        std::fs::write(ws.join("Cargo.lock"), format!("\u{feff}# bom\r\n{}", lk.replace("version = 4", "version = 4 # c1").replace('\n', "\r\n"))).unwrap();
        assert_eq!(h2, buildsig::compute_crate_code_sem_hash(&cdir));
        std::fs::write(ws.join("Cargo.lock"), lk.replace("version = 4", "version = 4 # c2")).unwrap();
        assert_eq!(h2, buildsig::compute_crate_code_sem_hash(&cdir));
        std::fs::write(ws.join("Cargo.lock"), lk.replace("#1111", "#2222")).unwrap();
        assert_ne!(h2, buildsig::compute_crate_code_sem_hash(&cdir));
        std::fs::write(ws.join("Cargo.lock"), lk.replace("1.0.140", "1.0.141")).unwrap();
        assert_ne!(h2, buildsig::compute_crate_code_sem_hash(&cdir));
        std::fs::write(ws.join("Cargo.lock"), lk.replace("0.12.0", "0.12.9")).unwrap();
        assert_eq!(h2, buildsig::compute_crate_code_sem_hash(&cdir));
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn inv10_workspace_lock_fail_closed_rerun_and_nested_depth_controls() {
        let ws = std::env::temp_dir().join(format!("klaw_xml_fc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let nd = ws.join("crates/group/nd");
        std::fs::create_dir_all(nd.join("src")).unwrap();
        std::fs::write(nd.join("src/lib.rs"), "pub fn f() -> u8 { 1 }\n").unwrap();
        std::fs::write(nd.join("Cargo.toml"), "[package]\nname = \"nd\"\nversion = \"0.1.0\"\n").unwrap();
        std::fs::write(ws.join("crates/Cargo.toml"), "# [workspace]\n[package]\nname = \"decoy\"\ndescription = \"\"\"\n[workspace]\n\"\"\"\n").unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/group/*\"]\n").unwrap();
        std::fs::write(ws.join("rust-toolchain.toml"), "[toolchain]\nchannel = \"1.100.1\"\n").unwrap();
        std::fs::write(ws.join("Cargo.lock"), "version = 4\n[[package]]\nname = \"a\"\nversion = \"0.1.0\"\n").unwrap();
        let mut rr = Vec::new();
        let h1 = buildsig::compute_crate_code_sem_hash_emit(&nd, |p| rr.push(p.to_path_buf()));
        for f in ["Cargo.lock", "Cargo.toml", "rust-toolchain.toml"] {
            assert!(rr.contains(&ws.join(f)), "missing rerun for {f}: {rr:?}");
        }
        std::fs::write(ws.join("Cargo.lock"), "version = 4\n[[package]]\nname = \"a\"\nversion = \"0.2.0\"\n").unwrap();
        assert_ne!(h1, buildsig::compute_crate_code_sem_hash_emit(&nd, |_| {}));
        std::fs::remove_file(ws.join("Cargo.lock")).unwrap();
        let mut mrr = Vec::new();
        let rm = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            buildsig::compute_crate_code_sem_hash_emit(&nd, |p| mrr.push(p.to_path_buf()))
        }));
        assert!(rm.is_err(), "missing lock must panic");
        assert!(mrr.contains(&ws.join("Cargo.lock")), "must emit rerun before missing-lock panic");
        std::fs::create_dir_all(ws.join("Cargo.lock")).unwrap();
        assert!(std::panic::catch_unwind(|| buildsig::compute_crate_code_sem_hash(&nd)).is_err());
        std::fs::remove_dir_all(ws.join("Cargo.lock")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/nonexistent/klaw_lock", ws.join("Cargo.lock")).unwrap();
            assert!(std::panic::catch_unwind(|| buildsig::compute_crate_code_sem_hash(&nd)).is_err());
            std::fs::remove_file(ws.join("Cargo.lock")).unwrap();
        }
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn inv10_lock_closure_version_qualified_edges_controls() {
        let lock_base = "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\ndependencies = [\n \"foo 1.0.0\",\n]\n\n[[package]]\nname = \"foo\"\nversion = \"1.0.0\"\nchecksum = \"aaa\"\n\n[[package]]\nname = \"foo\"\nversion = \"2.0.0\"\nchecksum = \"bbb\"\ndependencies = [\n \"bar\",\n]\n\n[[package]]\nname = \"bar\"\nversion = \"0.1.0\"\nchecksum = \"ccc\"\n\n[[package]]\nname = \"baz\"\nversion = \"0.1.0\"\nchecksum = \"ddd\"\n";
        let c1 = buildsig::extract_crate_lock_closure(lock_base, "demo");
        assert!(
            c1.lines().any(|l| l == "demo\t0.1.0\t\t\tfoo 1.0.0"),
            "root row must preserve version-qualified dep spec: {c1}"
        );
        assert!(
            c1.lines().any(|l| l == "foo\t1.0.0\t\taaa\t"),
            "used foo 1.0.0 row missing: {c1}"
        );
        assert!(
            !c1.lines().any(|l| l.starts_with("foo\t2.0.0\t")),
            "unused foo 2.0.0 must not enter closure: {c1}"
        );
        assert!(
            !c1.lines().any(|l| l.starts_with("bar\t0.1.0\t")),
            "dep of unused foo 2.0.0 must not enter closure: {c1}"
        );
        assert!(
            !c1.lines().any(|l| l.starts_with("baz\t0.1.0\t")),
            "unrelated baz must not enter closure: {c1}"
        );

        let lock_switched = lock_base.replace("\"foo 1.0.0\"", "\"foo 2.0.0\"");
        let c2 = buildsig::extract_crate_lock_closure(&lock_switched, "demo");
        assert_ne!(
            c1, c2,
            "switching dep edge foo 1.0.0 -> foo 2.0.0 must change closure"
        );
        assert!(
            c2.lines().any(|l| l == "foo\t2.0.0\t\tbbb\tbar"),
            "switched foo 2.0.0 row missing: {c2}"
        );
        assert!(
            c2.lines().any(|l| l == "bar\t0.1.0\t\tccc\t"),
            "transitive bar row missing: {c2}"
        );
        assert!(
            !c2.lines().any(|l| l.starts_with("foo\t1.0.0\t")),
            "former foo 1.0.0 must not remain in closure: {c2}"
        );

        // compute 경로 회귀: 합성 lock 에서 엣지 전환 시 해시 회전 + 미사용 버전 변경 불변
        let ws = std::env::temp_dir().join(format!("klaw_xml_lockver_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let cdir = ws.join("crates/demo");
        std::fs::create_dir_all(cdir.join("src")).unwrap();
        std::fs::write(cdir.join("src/lib.rs"), "pub fn f() -> u8 { 1 }\n").unwrap();
        std::fs::write(
            cdir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
        std::fs::write(ws.join("Cargo.lock"), lock_base).unwrap();
        let h0 = buildsig::compute_crate_code_sem_hash(&cdir);

        std::fs::write(
            ws.join("Cargo.lock"),
            lock_base
                .replace("bbb", "bbb-unused")
                .replace("ccc", "ccc-unused"),
        )
        .unwrap();
        assert_eq!(
            h0,
            buildsig::compute_crate_code_sem_hash(&cdir),
            "changing unused foo 2.0.0/bar must not rotate code_sem_hash"
        );

        std::fs::write(ws.join("Cargo.lock"), &lock_switched).unwrap();
        let h_switched = buildsig::compute_crate_code_sem_hash(&cdir);
        assert_ne!(
            h0, h_switched,
            "foo 1.0.0 -> foo 2.0.0 edge switch must rotate code_sem_hash"
        );

        std::fs::write(ws.join("Cargo.lock"), lock_switched.replace("bbb", "bbb-mut")).unwrap();
        assert_ne!(
            h_switched,
            buildsig::compute_crate_code_sem_hash(&cdir),
            "now-used foo 2.0.0 change must rotate code_sem_hash"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn inv10_root_package_workspace_self_manifest_controls() {
        let root = std::env::temp_dir().join(format!("klaw_xml_rootpkg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "pub fn root_fn() -> u8 { 1 }\n").unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"rootpkg\"\nversion = \"0.1.0\"\n\n[workspace]\nmembers = [\".\"]\n\n[dependencies]\nserde_json = \"1\"\n",
        )
        .unwrap();
        let lock_v1 = "version = 4\n\n[[package]]\nname = \"rootpkg\"\nversion = \"0.1.0\"\ndependencies = [\n \"serde_json\",\n]\n\n[[package]]\nname = \"serde_json\"\nversion = \"1.0.140\"\nchecksum = \"aaa\"\n\n[[package]]\nname = \"unused\"\nversion = \"0.1.0\"\nchecksum = \"zzz\"\n";
        std::fs::write(root.join("Cargo.lock"), lock_v1).unwrap();

        let mut rr = Vec::new();
        let h0 = buildsig::compute_crate_code_sem_hash_emit(&root, |p| rr.push(p.to_path_buf()));
        assert!(
            rr.contains(&root.join("Cargo.lock")),
            "root-package workspace must emit rerun for its own Cargo.lock: {rr:?}"
        );
        assert!(
            rr.contains(&root.join("Cargo.toml")),
            "root-package workspace must emit rerun for its own Cargo.toml: {rr:?}"
        );

        std::fs::write(root.join("Cargo.lock"), lock_v1.replace("zzz", "zz2")).unwrap();
        assert_eq!(
            h0,
            buildsig::compute_crate_code_sem_hash(&root),
            "unused lock package change in root-package workspace must not rotate code_sem_hash"
        );

        std::fs::write(root.join("Cargo.lock"), lock_v1.replace("1.0.140", "1.0.141")).unwrap();
        assert_ne!(
            h0,
            buildsig::compute_crate_code_sem_hash(&root),
            "lock-only bump in root-package workspace must rotate code_sem_hash"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn inv10_workspace_dependencies_dotted_path_controls() {
        let ws = std::env::temp_dir().join(format!("klaw_xml_dotpath_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let demo = ws.join("crates/demo");
        let dep = ws.join("crates/dep");
        std::fs::create_dir_all(demo.join("src")).unwrap();
        std::fs::create_dir_all(dep.join("src")).unwrap();
        std::fs::write(demo.join("src/lib.rs"), "pub fn demo_fn() -> u8 { 1 }\n").unwrap();
        std::fs::write(dep.join("src/lib.rs"), "pub fn dep_value() -> u8 { 1 }\n").unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\ndep.path = \"crates/dep\"\nserde_json.version = \"1\"\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\ndependencies = [\n \"dep\",\n]\n\n[[package]]\nname = \"dep\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            demo.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies]\ndep.workspace = true\n",
        )
        .unwrap();
        std::fs::write(
            dep.join("Cargo.toml"),
            "[package]\nname = \"dep\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let h0 = buildsig::compute_crate_code_sem_hash(&demo);
        // 음성: 의존 크레이트 주석 변경은 불변
        std::fs::write(
            dep.join("src/lib.rs"),
            "// note\npub fn dep_value() -> u8 { 1 }\n",
        )
        .unwrap();
        assert_eq!(
            h0,
            buildsig::compute_crate_code_sem_hash(&demo),
            "comment-only change in dotted-path workspace dep must not rotate"
        );
        // 양성: 점 표기 [workspace.dependencies] dep.path 로 연결된 크레이트 변경 시 회전
        std::fs::write(dep.join("src/lib.rs"), "pub fn dep_value() -> u8 { 2 }\n").unwrap();
        let h1 = buildsig::compute_crate_code_sem_hash(&demo);
        assert_ne!(
            h0, h1,
            "dotted workspace dep path source change must rotate code_sem_hash"
        );
        // 양성: 하위 의존 크레이트 Cargo.toml 변경 시 회전
        std::fs::write(
            dep.join("Cargo.toml"),
            "[package]\nname = \"dep\"\nversion = \"0.1.0\"\ndescription = \"v2\"\n",
        )
        .unwrap();
        assert_ne!(
            h1,
            buildsig::compute_crate_code_sem_hash(&demo),
            "dotted workspace dep Cargo.toml change must rotate code_sem_hash"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn inv10_wrapper_stdout_rerun_if_changed_m3b() {
        if std::env::var_os("KLAW_XML_WRAPPER_STDOUT_CHILD").is_some() {
            let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let h = buildsig::compute_crate_code_sem_hash(&manifest);
            println!("KLAW_XML_WRAPPER_CHILD_HASH={h}");
            return;
        }
        let exe = std::env::current_exe().expect("current_exe");
        let out = std::process::Command::new(&exe)
            .args([
                "--exact",
                "cache_sig_tests::inv10_wrapper_stdout_rerun_if_changed_m3b",
                "--nocapture",
            ])
            .env("KLAW_XML_WRAPPER_STDOUT_CHILD", "1")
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
            stdout.contains("KLAW_XML_WRAPPER_CHILD_HASH=KLW_CODE_"),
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
        let expected_manifest = format!(
            "cargo:rerun-if-changed={}",
            manifest.join("Cargo.toml").display()
        );
        assert!(
            rerun_lines.iter().any(|l| *l == expected_manifest),
            "wrapper stdout missing crate Cargo.toml rerun line: {rerun_lines:?}"
        );
        let expected_src = format!("cargo:rerun-if-changed={}", manifest.join("src").display());
        assert!(
            rerun_lines.iter().any(|l| *l == expected_src),
            "wrapper stdout missing crate src rerun line: {rerun_lines:?}"
        );
        assert!(
            rerun_lines.len() >= 5,
            "expected full rerun instruction set on wrapper stdout, got: {rerun_lines:?}"
        );
    }

    #[test]
    fn inv10_toml_triple_single_quote_multiline_controls() {
        let src_a = "description = '''\n# alpha\n  hi\n'''\n# trailing comment\n\n";
        let norm_a = buildsig::strip_toml_comments(src_a);
        assert!(
            !norm_a.starts_with("RAW\0"),
            "triple-single-quote literal must not fall back to RAW: {norm_a:?}"
        );
        assert!(
            norm_a.contains("# alpha"),
            "content inside ''' must be preserved: {norm_a:?}"
        );
        assert!(
            !norm_a.contains("trailing"),
            "comment after ''' must be stripped: {norm_a:?}"
        );
        assert_ne!(
            norm_a,
            buildsig::strip_toml_comments("description = '''\n# beta\n  hi\n'''\n# trailing comment\n\n"),
            "edit inside ''' literal must alter normalized output"
        );
        assert_ne!(
            norm_a,
            buildsig::strip_toml_comments("description = '''\n# alpha\n    hi\n'''\n# trailing comment\n\n"),
            "whitespace inside ''' literal must be preserved"
        );
        assert_eq!(
            norm_a,
            buildsig::strip_toml_comments("description = '''\n# alpha\n  hi\n'''\n# other comment\n\n\n"),
            "outside-comment/blank edit must normalize identically"
        );

        // compute 경로 회귀: 크레이트 Cargo.toml 의 ''' 필드 내부 변경 회전 + 바깥 주석 변경 불변
        let ws = std::env::temp_dir().join(format!("klaw_xml_tsq_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let cdir = ws.join("crates/demo");
        std::fs::create_dir_all(cdir.join("src")).unwrap();
        std::fs::write(cdir.join("src/lib.rs"), "pub fn f() -> u8 { 1 }\n").unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
        std::fs::write(
            ws.join("Cargo.lock"),
            "version = 4\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            cdir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\ndescription = '''\n# alpha\n  hi\n'''\n# trailing comment\n",
        )
        .unwrap();
        let h1 = buildsig::compute_crate_code_sem_hash(&cdir);
        std::fs::write(
            cdir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\ndescription = '''\n# alpha\n  hi\n'''\n# another outside comment\n\n",
        )
        .unwrap();
        assert_eq!(
            h1,
            buildsig::compute_crate_code_sem_hash(&cdir),
            "outside-comment edit around ''' literal must not rotate code_sem_hash"
        );
        std::fs::write(
            cdir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\ndescription = '''\n# beta\n  hi\n'''\n# trailing comment\n",
        )
        .unwrap();
        assert_ne!(
            h1,
            buildsig::compute_crate_code_sem_hash(&cdir),
            "edit inside ''' literal must rotate code_sem_hash"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn inv10_optional_regular_file_panic_controls() {
        let ws = std::env::temp_dir().join(format!("klaw_xml_optreg_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let cdir = ws.join("crates/demo");
        std::fs::create_dir_all(cdir.join("src")).unwrap();
        std::fs::write(cdir.join("src/lib.rs"), "pub fn f() -> u8 { 1 }\n").unwrap();
        std::fs::write(
            cdir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
        std::fs::write(
            ws.join("Cargo.lock"),
            "version = 4\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let h0 = buildsig::compute_crate_code_sem_hash(&cdir);

        // rust-toolchain.toml 이 디렉터리 -> 패닉
        std::fs::create_dir(ws.join("rust-toolchain.toml")).unwrap();
        assert!(
            std::panic::catch_unwind(|| buildsig::compute_crate_code_sem_hash(&cdir)).is_err(),
            "directory rust-toolchain.toml must panic in buildsig"
        );
        std::fs::remove_dir(ws.join("rust-toolchain.toml")).unwrap();

        // rust-toolchain.toml 깨진 심링크 -> 패닉 + rerun 선방출
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/nonexistent/klaw_tc", ws.join("rust-toolchain.toml"))
                .unwrap();
            let mut rr = Vec::new();
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                buildsig::compute_crate_code_sem_hash_emit(&cdir, |p| rr.push(p.to_path_buf()))
            }));
            assert!(res.is_err(), "broken symlink rust-toolchain.toml must panic");
            assert!(
                rr.contains(&ws.join("rust-toolchain.toml")),
                "must emit rerun before broken-symlink panic: {rr:?}"
            );
            std::fs::remove_file(ws.join("rust-toolchain.toml")).unwrap();
        }

        // 선택적 build.rs 가 디렉터리 -> 패닉
        std::fs::create_dir(cdir.join("build.rs")).unwrap();
        assert!(
            std::panic::catch_unwind(|| buildsig::compute_crate_code_sem_hash(&cdir)).is_err(),
            "directory build.rs must panic in buildsig"
        );
        std::fs::remove_dir(cdir.join("build.rs")).unwrap();

        // 공유 buildsig.rs 후보가 디렉터리 -> 패닉
        std::fs::create_dir(ws.join("crates/buildsig.rs")).unwrap();
        assert!(
            std::panic::catch_unwind(|| buildsig::compute_crate_code_sem_hash(&cdir)).is_err(),
            "directory shared buildsig.rs must panic in buildsig"
        );
        std::fs::remove_dir(ws.join("crates/buildsig.rs")).unwrap();

        assert_eq!(
            h0,
            buildsig::compute_crate_code_sem_hash(&cdir),
            "baseline hash must return after removing non-regular inputs"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn inv10_path_build_dependencies_closure_control() {
        let ws = std::env::temp_dir().join(format!("klaw_xml_builddep_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let demo = ws.join("crates/demo");
        let dep = ws.join("crates/dep");
        std::fs::create_dir_all(demo.join("src")).unwrap();
        std::fs::create_dir_all(dep.join("src")).unwrap();
        std::fs::write(demo.join("src/lib.rs"), "pub fn demo_fn() -> u8 { 1 }\n").unwrap();
        std::fs::write(dep.join("src/lib.rs"), "pub fn build_probe() -> u8 { 1 }\n").unwrap();
        std::fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
        std::fs::write(
            ws.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\ndependencies = [\n \"dep\",\n]\n\n[[package]]\nname = \"dep\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            dep.join("Cargo.toml"),
            "[package]\nname = \"dep\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        // [build-dependencies] 인라인 테이블
        std::fs::write(
            demo.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[build-dependencies]\ndep = { path = \"../dep\" }\n",
        )
        .unwrap();
        let h0 = buildsig::compute_crate_code_sem_hash(&demo);
        std::fs::write(dep.join("src/lib.rs"), "pub fn build_probe() -> u8 { 2 }\n").unwrap();
        let h1 = buildsig::compute_crate_code_sem_hash(&demo);
        assert_ne!(
            h0, h1,
            "path build-dependency source change must rotate code_sem_hash"
        );

        // [build-dependencies.dep] 하위 테이블
        std::fs::write(
            demo.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[build-dependencies.dep]\npath = \"../dep\"\n",
        )
        .unwrap();
        let h2 = buildsig::compute_crate_code_sem_hash(&demo);
        std::fs::write(dep.join("src/lib.rs"), "pub fn build_probe() -> u8 { 3 }\n").unwrap();
        let h3 = buildsig::compute_crate_code_sem_hash(&demo);
        assert_ne!(
            h2, h3,
            "[build-dependencies.dep] path change must rotate code_sem_hash"
        );

        // target.'cfg(unix)'.build-dependencies
        std::fs::write(
            demo.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[target.'cfg(unix)'.build-dependencies]\ndep = { path = \"../dep\" }\n",
        )
        .unwrap();
        let h4 = buildsig::compute_crate_code_sem_hash(&demo);
        std::fs::write(dep.join("src/lib.rs"), "pub fn build_probe() -> u8 { 4 }\n").unwrap();
        let h5 = buildsig::compute_crate_code_sem_hash(&demo);
        assert_ne!(
            h4, h5,
            "target build-dependencies path change must rotate code_sem_hash"
        );

        // 음성: dev-dependencies 경로 의존은 클로저 밖
        std::fs::write(
            demo.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dev-dependencies]\ndep = { path = \"../dep\" }\n",
        )
        .unwrap();
        let h6 = buildsig::compute_crate_code_sem_hash(&demo);
        std::fs::write(dep.join("src/lib.rs"), "pub fn build_probe() -> u8 { 5 }\n").unwrap();
        assert_eq!(
            h6,
            buildsig::compute_crate_code_sem_hash(&demo),
            "dev-dependencies path change must not rotate code_sem_hash"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn inv10_toml_literal_and_spaced_dotted_path_variants_rotate() {
        let ws = std::env::temp_dir().join(format!("klaw_xml_pathvar_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let demo = ws.join("crates/demo");
        let dep = ws.join("crates/dep");
        std::fs::create_dir_all(demo.join("src")).unwrap();
        std::fs::create_dir_all(dep.join("src")).unwrap();
        std::fs::write(demo.join("src/lib.rs"), "pub fn demo_fn() -> u8 { 1 }\n").unwrap();
        let dep_base = "pub fn dep_value() -> u8 { 1 }\n";
        let dep_comment = "// note\npub fn dep_value() -> u8 { 1 }\n";
        let dep_changed = "pub fn dep_value() -> u8 { 2 }\n";
        std::fs::write(dep.join("src/lib.rs"), dep_base).unwrap();
        std::fs::write(
            dep.join("Cargo.toml"),
            "[package]\nname = \"dep\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\ndependencies = [\n \"dep\",\n]\n\n[[package]]\nname = \"dep\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        let plain_ws = "[workspace]\nmembers = [\"crates/*\"]\n";
        let demo_ws_true =
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies]\ndep.workspace = true\n";

        // 독립 검증 #issuecomment-8036894393 validNB-1 의 과소무효화 변형 7종
        let variants: [(&str, &str, &str); 10] = [
            (
                "workspace dotted literal string: dep.path = 'crates/dep'",
                "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\ndep.path = 'crates/dep'\n",
                demo_ws_true,
            ),
            (
                "workspace dotted spaced key: dep . path = \"crates/dep\"",
                "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\ndep . path = \"crates/dep\"\n",
                demo_ws_true,
            ),
            (
                "workspace dotted quoted key: 'dep'.path = \"crates/dep\"",
                "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\n'dep'.path = \"crates/dep\"\n",
                demo_ws_true,
            ),
            (
                "spaced workspace header + spaced dotted literal: [ workspace . dependencies ] dep . path = 'crates/dep'",
                "[workspace]\nmembers = [\"crates/*\"]\n[ workspace . dependencies ]\ndep . path = 'crates/dep'\n",
                demo_ws_true,
            ),
            (
                "direct inline literal path: dep = { path = '../dep' }",
                plain_ws,
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies]\ndep = { path = '../dep' }\n",
            ),
            (
                "direct sub-table literal path: [dependencies.dep] path = '../dep'",
                plain_ws,
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies.dep]\npath = '../dep'\n",
            ),
            (
                "direct dotted literal path: dep.path = '../dep'",
                plain_ws,
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n[dependencies]\ndep.path = '../dep'\n",
            ),
            (
                "workspace dotted multiline basic path: dep.path = \"\"\"crates/dep\"\"\"",
                "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\ndep.path = \"\"\"crates/dep\"\"\"\n",
                demo_ws_true,
            ),
            (
                "workspace dotted multiline literal path: dep.path = '''crates/dep'''",
                "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\ndep.path = '''crates/dep'''\n",
                demo_ws_true,
            ),
            (
                "workspace dotted spaced multiline basic path: dep . path = \"\"\"crates/dep\"\"\"",
                "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\ndep . path = \"\"\"crates/dep\"\"\"\n",
                demo_ws_true,
            ),
        ];

        for (label, ws_toml, demo_toml) in variants {
            std::fs::write(ws.join("Cargo.toml"), ws_toml).unwrap();
            std::fs::write(demo.join("Cargo.toml"), demo_toml).unwrap();
            std::fs::write(dep.join("src/lib.rs"), dep_base).unwrap();
            let h0 = buildsig::compute_crate_code_sem_hash(&demo);

            // 음성 대조: 의존 소스 주석 변경은 불변
            std::fs::write(dep.join("src/lib.rs"), dep_comment).unwrap();
            assert_eq!(
                h0,
                buildsig::compute_crate_code_sem_hash(&demo),
                "comment-only dep source change must not rotate ({label})"
            );

            // 양성 대조: 의존 소스 변경은 해시 회전
            std::fs::write(dep.join("src/lib.rs"), dep_changed).unwrap();
            assert_ne!(
                h0,
                buildsig::compute_crate_code_sem_hash(&demo),
                "dep source change must rotate code_sem_hash ({label})"
            );
        }

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn inv10_lock_closure_source_qualified_edges_controls() {
        let src_git = "git+https://example.invalid/foo?rev=aaa";
        let src_reg = "registry+https://github.com/rust-lang/crates.io-index";
        let lock_base = format!(
            "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\ndependencies = [\n \"foo 1.0.0 ({src_git})\",\n]\n\n[[package]]\nname = \"foo\"\nversion = \"1.0.0\"\nsource = \"{src_reg}\"\nchecksum = \"reg\"\ndependencies = [\n \"bar\",\n]\n\n[[package]]\nname = \"foo\"\nversion = \"1.0.0\"\nsource = \"{src_git}\"\nchecksum = \"git\"\ndependencies = [\n \"baz\",\n]\n\n[[package]]\nname = \"bar\"\nversion = \"0.1.0\"\nchecksum = \"bbb\"\n\n[[package]]\nname = \"baz\"\nversion = \"0.1.0\"\nchecksum = \"ccc\"\n"
        );
        let c1 = buildsig::extract_crate_lock_closure(&lock_base, "demo");
        let git_row = format!("foo\t1.0.0\t{src_git}\tgit\tbaz");
        let reg_row = format!("foo\t1.0.0\t{src_reg}\treg\tbar");
        assert!(
            c1.lines().any(|l| l == git_row),
            "source-qualified git foo row must be in closure: {c1}"
        );
        assert!(
            !c1.lines().any(|l| l == reg_row),
            "same name+version registry foo must be excluded by source qualifier: {c1}"
        );
        assert!(
            !c1.lines().any(|l| l.starts_with("bar\t0.1.0\t")),
            "dep of excluded registry foo must not enter closure: {c1}"
        );
        assert!(
            c1.lines().any(|l| l == "baz\t0.1.0\t\tccc\t"),
            "transitive baz row missing: {c1}"
        );

        let qual_switch = format!("foo 1.0.0 ({src_git})");
        let qual_reg = format!("foo 1.0.0 ({src_reg})");
        let lock_switched = lock_base.replace(&qual_switch, &qual_reg);
        let c2 = buildsig::extract_crate_lock_closure(&lock_switched, "demo");
        assert_ne!(
            c1, c2,
            "switching source qualifier git -> registry must change closure"
        );
        assert!(
            c2.lines().any(|l| l == reg_row),
            "registry foo row missing after switch: {c2}"
        );
        assert!(
            c2.lines().any(|l| l == "bar\t0.1.0\t\tbbb\t"),
            "bar row missing after switch: {c2}"
        );
        assert!(
            !c2.lines().any(|l| l == git_row),
            "git foo row must leave closure after switch: {c2}"
        );
        assert!(
            !c2.lines().any(|l| l == "baz\t0.1.0\t\tccc\t"),
            "baz must leave closure after switch: {c2}"
        );

        // compute 경로 대조: 미사용 소스 엔트리 변경 불변 vs 사용 엔트리 변경 회전 vs 수식어 전환 회전
        let ws = std::env::temp_dir().join(format!("klaw_xml_locksrc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let cdir = ws.join("crates/demo");
        std::fs::create_dir_all(cdir.join("src")).unwrap();
        std::fs::write(cdir.join("src/lib.rs"), "pub fn f() -> u8 { 1 }\n").unwrap();
        std::fs::write(
            cdir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        )
        .unwrap();
        std::fs::write(ws.join("Cargo.lock"), &lock_base).unwrap();
        let h0 = buildsig::compute_crate_code_sem_hash(&cdir);

        let unused_edit = lock_base
            .replace("checksum = \"reg\"", "checksum = \"reg2\"")
            .replace("checksum = \"bbb\"", "checksum = \"bbb2\"");
        std::fs::write(ws.join("Cargo.lock"), &unused_edit).unwrap();
        assert_eq!(
            h0,
            buildsig::compute_crate_code_sem_hash(&cdir),
            "unused registry foo/bar change must not rotate code_sem_hash"
        );

        let used_edit = lock_base.replace("checksum = \"git\"", "checksum = \"git2\"");
        std::fs::write(ws.join("Cargo.lock"), &used_edit).unwrap();
        assert_ne!(
            h0,
            buildsig::compute_crate_code_sem_hash(&cdir),
            "used git-qualified foo change must rotate code_sem_hash"
        );

        std::fs::write(ws.join("Cargo.lock"), &lock_switched).unwrap();
        let h_sw = buildsig::compute_crate_code_sem_hash(&cdir);
        assert_ne!(
            h0, h_sw,
            "source qualifier switch must rotate code_sem_hash"
        );

        std::fs::write(
            ws.join("Cargo.lock"),
            lock_switched.replace("checksum = \"bbb\"", "checksum = \"bbb2\""),
        )
        .unwrap();
        assert_ne!(
            h_sw,
            buildsig::compute_crate_code_sem_hash(&cdir),
            "newly used registry foo's bar change must rotate code_sem_hash"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn inv10_lock_closure_modifier_mismatch_name_fallback_controls() {
        // 수식어(버전·소스)가 어떤 엔트리와도 맞지 않는 의존 지정자는 과소 무효화 대신 같은 이름
        // 후보 전체로 폴백한다(INV-10 양성). 수식어가 일치하면 그 엔트리만 포함하고 다른 동명
        // 버전은 제외한다(INV-10 음성).
        let src_reg = "registry+https://github.com/rust-lang/crates.io-index";
        let lock_mismatch = "version = 4\n\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\ndependencies = [\n \"foo 9.9.9\",\n]\n\n[[package]]\nname = \"foo\"\nversion = \"1.0.0\"\nchecksum = \"aaa\"\ndependencies = [\n \"bar\",\n]\n\n[[package]]\nname = \"foo\"\nversion = \"2.0.0\"\nchecksum = \"bbb\"\ndependencies = [\n \"baz\",\n]\n\n[[package]]\nname = \"bar\"\nversion = \"0.1.0\"\nchecksum = \"ccc\"\n\n[[package]]\nname = \"baz\"\nversion = \"0.1.0\"\nchecksum = \"ddd\"\n";
        let c_mismatch = buildsig::extract_crate_lock_closure(lock_mismatch, "demo");
        assert!(
            c_mismatch.lines().any(|l| l == "foo\t1.0.0\t\taaa\tbar"),
            "version-mismatch fallback must include foo 1.0.0: {c_mismatch}"
        );
        assert!(
            c_mismatch
                .lines()
                .any(|l| l == "foo\t2.0.0\t\tbbb\tbaz"),
            "version-mismatch fallback must include all same-name candidates (foo 2.0.0): {c_mismatch}"
        );
        assert!(
            c_mismatch.lines().any(|l| l == "bar\t0.1.0\t\tccc\t")
                && c_mismatch.lines().any(|l| l == "baz\t0.1.0\t\tddd\t"),
            "transitive deps of fallback candidates must enter closure: {c_mismatch}"
        );

        // 소스 수식어 불일치도 같은 이름 후보 전체로 폴백한다.
        let dep_src_mismatch = format!("\"foo 1.0.0 ({src_reg})\"");
        let lock_src_mismatch = lock_mismatch.replace("\"foo 9.9.9\"", &dep_src_mismatch);
        let c_src_mismatch = buildsig::extract_crate_lock_closure(&lock_src_mismatch, "demo");
        assert!(
            c_src_mismatch
                .lines()
                .any(|l| l == "foo\t1.0.0\t\taaa\tbar")
                && c_src_mismatch
                    .lines()
                    .any(|l| l == "foo\t2.0.0\t\tbbb\tbaz"),
            "source-mismatch fallback must include all same-name candidates: {c_src_mismatch}"
        );

        // 음성 대조: 수식어가 일치하면 그 엔트리만 포함하고 다른 동명 버전은 제외한다.
        let lock_matched = lock_mismatch.replace("\"foo 9.9.9\"", "\"foo 1.0.0\"");
        let c_matched = buildsig::extract_crate_lock_closure(&lock_matched, "demo");
        assert!(
            c_matched.lines().any(|l| l == "foo\t1.0.0\t\taaa\tbar")
                && c_matched.lines().any(|l| l == "bar\t0.1.0\t\tccc\t"),
            "matched modifier must include foo 1.0.0 and bar: {c_matched}"
        );
        assert!(
            !c_matched.lines().any(|l| l.starts_with("foo\t2.0.0\t"))
                && !c_matched.lines().any(|l| l.starts_with("baz\t0.1.0\t")),
            "matched modifier must exclude foo 2.0.0 and its dep baz: {c_matched}"
        );

        // compute 경로 양성/음성 대조: 폴백으로 포함된 동명 후보의 체크섬 변경은 해시를 회전하고,
        // 수식어가 일치해 제외된 동명 후보의 변경은 해시를 흔들지 않는다.
        let ws = std::env::temp_dir().join(format!("klaw_xml_lockfallback_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let cdir = ws.join("crates/demo");
        std::fs::create_dir_all(cdir.join("src")).unwrap();
        std::fs::write(cdir.join("src/lib.rs"), "pub fn f() -> u8 { 1 }\n").unwrap();
        std::fs::write(
            cdir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/*\"]\n",
        )
        .unwrap();

        std::fs::write(ws.join("Cargo.lock"), lock_mismatch).unwrap();
        let h_mismatch = buildsig::compute_crate_code_sem_hash(&cdir);
        std::fs::write(
            ws.join("Cargo.lock"),
            lock_mismatch.replace("checksum = \"bbb\"", "checksum = \"bbb2\""),
        )
        .unwrap();
        assert_ne!(
            h_mismatch,
            buildsig::compute_crate_code_sem_hash(&cdir),
            "fallback-included same-name candidate checksum change must rotate code_sem_hash"
        );

        std::fs::write(ws.join("Cargo.lock"), &lock_matched).unwrap();
        let h_matched = buildsig::compute_crate_code_sem_hash(&cdir);
        std::fs::write(
            ws.join("Cargo.lock"),
            lock_matched.replace("checksum = \"bbb\"", "checksum = \"bbb2\""),
        )
        .unwrap();
        assert_eq!(
            h_matched,
            buildsig::compute_crate_code_sem_hash(&cdir),
            "excluded same-name candidate change must not rotate code_sem_hash when modifier matches"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn inv10_alias_same_name_path_deps_closure_controls() {
        // cue #13235 반례: 같은 package `dep` 의 0.1.0/0.2.0 별칭 path deps.
        // `dep01 = { package = "dep", path = ... }` 와 `dep02 = ...` 가 둘 다 추적되어야 한다.
        let ws = std::env::temp_dir().join(format!("klaw_xml_alias_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let app = ws.join("crates/app");
        let old_alias = ws.join("crates/dep01");
        let new_alias = ws.join("crates/dep02");
        for dir in [&app, &old_alias, &new_alias] {
            std::fs::create_dir_all(dir.join("src")).unwrap();
        }
        std::fs::write(app.join("src/lib.rs"), "pub fn app_fn() -> u8 { 1 }\n").unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/app\"]\nexclude = [\"crates/dep01\", \"crates/dep02\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"dep 0.1.0\",\n \"dep 0.2.0\",\n]\n\n[[package]]\nname = \"dep\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"dep\"\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        std::fs::write(
            old_alias.join("Cargo.toml"),
            "[package]\nname = \"dep\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            new_alias.join("Cargo.toml"),
            "[package]\nname = \"dep\"\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        let old_base = "pub fn old_value() -> u8 { 1 }\n";
        let new_base = "pub fn new_value() -> u8 { 2 }\n";
        std::fs::write(old_alias.join("src/lib.rs"), old_base).unwrap();
        std::fs::write(new_alias.join("src/lib.rs"), new_base).unwrap();

        let inline = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\ndep01 = { package = \"dep\", path = \"../dep01\", version = \"0.1.0\" }\ndep02 = { package = \"dep\", path = \"../dep02\", version = \"0.2.0\" }\n";
        let subtable = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies.dep01]\npackage = \"dep\"\npath = \"../dep01\"\nversion = \"0.1.0\"\n[dependencies.dep02]\npackage = \"dep\"\npath = \"../dep02\"\nversion = \"0.2.0\"\n";

        for (label, app_toml) in [("inline", inline), ("subtable", subtable)] {
            std::fs::write(app.join("Cargo.toml"), app_toml).unwrap();
            std::fs::write(old_alias.join("src/lib.rs"), old_base).unwrap();
            std::fs::write(new_alias.join("src/lib.rs"), new_base).unwrap();

            let mut rr = Vec::new();
            let h0 = buildsig::compute_crate_code_sem_hash_emit(&app, |p| rr.push(p.to_path_buf()));
            let has_suffix = |p: &std::path::Path, suffix: &str| {
                p.to_string_lossy().replace('\\', "/").ends_with(suffix)
            };
            for suffix in [
                "dep01/Cargo.toml",
                "dep01/src/lib.rs",
                "dep02/Cargo.toml",
                "dep02/src/lib.rs",
            ] {
                assert!(
                    rr.iter().any(|p| has_suffix(p, suffix)),
                    "{label}: missing rerun-if-changed for {suffix}: {rr:?}"
                );
            }

            // 음성: old alias 주석 변경·무관 파일/디렉터리 추가는 해시 불변
            std::fs::write(
                old_alias.join("src/lib.rs"),
                "// note\npub fn old_value() -> u8 { 1 }\n",
            )
            .unwrap();
            assert_eq!(
                h0,
                buildsig::compute_crate_code_sem_hash(&app),
                "{label}: comment-only old alias edit must not rotate"
            );
            std::fs::write(old_alias.join("src/lib.rs"), old_base).unwrap();
            std::fs::write(ws.join("unrelated.txt"), "unrelated\n").unwrap();
            std::fs::create_dir_all(ws.join("crates/unrelated/src")).unwrap();
            std::fs::write(
                ws.join("crates/unrelated/src/lib.rs"),
                "pub fn unrelated() -> u8 { 3 }\n",
            )
            .unwrap();
            assert_eq!(
                h0,
                buildsig::compute_crate_code_sem_hash(&app),
                "{label}: unrelated file/directory must not rotate"
            );
            std::fs::remove_file(ws.join("unrelated.txt")).unwrap();
            std::fs::remove_dir_all(ws.join("crates/unrelated")).unwrap();

            // 양성 1: old alias 소스 변경 → 회전
            std::fs::write(old_alias.join("src/lib.rs"), "pub fn old_value() -> u8 { 9 }\n")
                .unwrap();
            assert_ne!(
                h0,
                buildsig::compute_crate_code_sem_hash(&app),
                "{label}: old alias source change must rotate code_sem_hash"
            );
            std::fs::write(old_alias.join("src/lib.rs"), old_base).unwrap();
            assert_eq!(
                h0,
                buildsig::compute_crate_code_sem_hash(&app),
                "{label}: restoring old alias source must restore hash"
            );

            // 양성 2: new alias 소스 변경 → 회전
            std::fs::write(new_alias.join("src/lib.rs"), "pub fn new_value() -> u8 { 7 }\n")
                .unwrap();
            assert_ne!(
                h0,
                buildsig::compute_crate_code_sem_hash(&app),
                "{label}: new alias source change must rotate code_sem_hash"
            );
        }

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn inv10_workspace_inherited_alias_path_deps_closure_controls() {
        // `[workspace.dependencies]` 별칭과 멤버의 `.workspace = true` /
        // `{ workspace = true, package = "dep" }` 상속 경로에서도 같은 이름 별칭 둘 다 추적되어야 한다.
        let ws = std::env::temp_dir().join(format!("klaw_xml_wsalias_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let app = ws.join("crates/app");
        let old_alias = ws.join("crates/dep01");
        let new_alias = ws.join("crates/dep02");
        for dir in [&app, &old_alias, &new_alias] {
            std::fs::create_dir_all(dir.join("src")).unwrap();
        }
        std::fs::write(app.join("src/lib.rs"), "pub fn app_fn() -> u8 { 1 }\n").unwrap();
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/app\"]\nexclude = [\"crates/dep01\", \"crates/dep02\"]\nresolver = \"2\"\n\n[workspace.dependencies]\ndep01 = { package = \"dep\", path = \"crates/dep01\", version = \"0.1.0\" }\ndep02 = { package = \"dep\", path = \"crates/dep02\", version = \"0.2.0\" }\n",
        )
        .unwrap();
        std::fs::write(
            ws.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\n \"dep 0.1.0\",\n \"dep 0.2.0\",\n]\n\n[[package]]\nname = \"dep\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"dep\"\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        std::fs::write(
            old_alias.join("Cargo.toml"),
            "[package]\nname = \"dep\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            new_alias.join("Cargo.toml"),
            "[package]\nname = \"dep\"\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        let old_base = "pub fn old_value() -> u8 { 1 }\n";
        let new_base = "pub fn new_value() -> u8 { 2 }\n";
        std::fs::write(old_alias.join("src/lib.rs"), old_base).unwrap();
        std::fs::write(new_alias.join("src/lib.rs"), new_base).unwrap();
        std::fs::write(
            app.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n[dependencies]\ndep01.workspace = true\ndep02 = { workspace = true, package = \"dep\" }\n",
        )
        .unwrap();

        let mut rr = Vec::new();
        let h0 = buildsig::compute_crate_code_sem_hash_emit(&app, |p| rr.push(p.to_path_buf()));
        for suffix in [
            "dep01/Cargo.toml",
            "dep01/src/lib.rs",
            "dep02/Cargo.toml",
            "dep02/src/lib.rs",
        ] {
            assert!(
                rr.iter().any(|p| p
                    .to_string_lossy()
                    .replace('\\', "/")
                    .ends_with(suffix)),
                "workspace alias: missing rerun-if-changed for {suffix}: {rr:?}"
            );
        }

        std::fs::write(old_alias.join("src/lib.rs"), "pub fn old_value() -> u8 { 9 }\n").unwrap();
        assert_ne!(
            h0,
            buildsig::compute_crate_code_sem_hash(&app),
            "workspace alias: old alias source change must rotate code_sem_hash"
        );
        std::fs::write(old_alias.join("src/lib.rs"), old_base).unwrap();
        std::fs::write(new_alias.join("src/lib.rs"), "pub fn new_value() -> u8 { 7 }\n").unwrap();
        assert_ne!(
            h0,
            buildsig::compute_crate_code_sem_hash(&app),
            "workspace alias: new alias source change must rotate code_sem_hash"
        );
        std::fs::write(new_alias.join("src/lib.rs"), new_base).unwrap();
        std::fs::write(ws.join("unrelated.txt"), "unrelated\n").unwrap();
        assert_eq!(
            h0,
            buildsig::compute_crate_code_sem_hash(&app),
            "workspace alias: unrelated file must not rotate"
        );

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn inv10_blk5_five_path_dep_forms_positive_and_negative_controls() {
        let ws = std::env::temp_dir().join(format!("klaw_xml_blk5_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&ws);
        let app = ws.join("crates/app");
        let d_comma = ws.join("crates/with,comma");
        let d_patch = ws.join("crates/patched_dep");
        let d_dot = ws.join("crates/dotdep");
        let d_wsdot = ws.join("crates/wsdot");
        let d_devname = ws.join("crates/devdep");
        let d_unused = ws.join("crates/unused_patch");

        for (dir, pkg_name) in [
            (&app, "app"),
            (&d_comma, "comma_dep"),
            (&d_patch, "patched_dep"),
            (&d_dot, "dotdep"),
            (&d_wsdot, "wsdot"),
            (&d_devname, "dev-dependencies"),
            (&d_unused, "unused_patch"),
        ] {
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname = \"{pkg_name}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
            std::fs::write(dir.join("src/lib.rs"), "pub fn val() -> u8 { 1 }\n").unwrap();
        }

        let lock_src = concat!(
            "version = 4\n\n",
            "[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n",
            "dependencies = [\n \"comma_dep\",\n \"dev-dependencies\",\n \"dotdep\",\n \"ext_mid\",\n \"patched_dep\",\n \"wsdot\",\n \"unused_patch\",\n]\n\n",
            "[[package]]\nname = \"comma_dep\"\nversion = \"0.1.0\"\n\n",
            "[[package]]\nname = \"dev-dependencies\"\nversion = \"0.1.0\"\n\n",
            "[[package]]\nname = \"dotdep\"\nversion = \"0.1.0\"\n\n",
            "[[package]]\nname = \"ext_mid\"\nversion = \"1.0.0\"\n",
            "source = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
            "checksum = \"111\"\n",
            "dependencies = [\n \"patched_dep\",\n]\n\n",
            "[[package]]\nname = \"patched_dep\"\nversion = \"0.1.0\"\n\n",
            "[[package]]\nname = \"wsdot\"\nversion = \"0.1.0\"\n\n",
            "[[package]]\nname = \"unused_patch\"\nversion = \"0.1.0\"\n",
        );
        std::fs::write(ws.join("Cargo.lock"), lock_src).unwrap();

        let base_ws = "[workspace]\nmembers = [\"crates/app\"]\nexclude = [\"crates/with,comma\", \"crates/patched_dep\", \"crates/dotdep\", \"crates/wsdot\", \"crates/devdep\", \"crates/unused_patch\"]\nresolver = \"2\"\n";
        let pkg_hdr = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";

        let cases: Vec<(&str, String, String, &std::path::Path, &str)> = vec![
            // 1. comma 포함 path
            (
                "comma_inline_after_features",
                base_ws.to_string(),
                format!("{pkg_hdr}[dependencies]\ncomma_dep = {{ features = [\"a,b\", \"c\"], path = \"../with,comma\" }}\n"),
                &d_comma,
                "with,comma",
            ),
            (
                "comma_subtable_literal",
                base_ws.to_string(),
                format!("{pkg_hdr}[dependencies.comma_dep]\npath = '../with,comma'\n"),
                &d_comma,
                "with,comma",
            ),
            (
                "comma_workspace_inline",
                format!("{base_ws}[workspace.dependencies]\ncomma_dep = {{ path = \"crates/with,comma\", default-features = false }}\n"),
                format!("{pkg_hdr}[dependencies]\ncomma_dep = {{ workspace = true, features = [\"x,y\"] }}\n"),
                &d_comma,
                "with,comma",
            ),
            (
                "comma_escaped_u002c",
                base_ws.to_string(),
                format!("{pkg_hdr}[dependencies]\ncomma_dep = {{ path = \"../with\\u002ccomma\" }}\n"),
                &d_comma,
                "with,comma",
            ),
            // 2. [patch.crates-io] 및 [patch] 변형
            (
                "patch_crates_io_inline",
                format!("{base_ws}[patch.crates-io]\npatched_dep = {{ path = \"crates/patched_dep\" }}\nunused_patch = {{ path = \"crates/unused_patch\" }}\n"),
                format!("{pkg_hdr}[dependencies]\npatched_dep = \"0.1.0\"\n"),
                &d_patch,
                "patched_dep",
            ),
            (
                "patch_crates_io_subtable",
                format!("{base_ws}[patch.crates-io.patched_dep]\npath = \"crates/patched_dep\"\n"),
                format!("{pkg_hdr}[dependencies]\npatched_dep = {{ version = \"0.1.0\" }}\n"),
                &d_patch,
                "patched_dep",
            ),
            (
                "patch_section_dotted",
                format!("{base_ws}[patch]\ncrates-io.patched_dep.path = \"crates/patched_dep\"\n"),
                format!("{pkg_hdr}[dependencies]\npatched_dep = \"0.1.0\"\n"),
                &d_patch,
                "patched_dep",
            ),
            (
                "patch_git_url_renamed",
                format!("{base_ws}[patch.'https://example.invalid/repo.git']\np_alias = {{ package = \"patched_dep\", path = \"crates/patched_dep\" }}\n"),
                format!("{pkg_hdr}[dependencies]\npatched_dep = {{ git = \"https://example.invalid/repo.git\" }}\n"),
                &d_patch,
                "patched_dep",
            ),
            (
                "patch_transitive_via_lock",
                format!("{base_ws}[patch.crates-io]\npatched_dep = {{ path = \"crates/patched_dep\" }}\n"),
                format!("{pkg_hdr}[dependencies]\next_mid = \"1.0.0\"\n"),
                &d_patch,
                "patched_dep",
            ),
            // 3. dotted dependencies.dep.path (루트 레벨·target 하위)
            (
                "top_level_dotted_dep_path",
                base_ws.to_string(),
                format!("dependencies.dotdep.path = \"../dotdep\"\n{pkg_hdr}"),
                &d_dot,
                "dotdep",
            ),
            (
                "top_level_dotted_dep_inline",
                base_ws.to_string(),
                format!("dependencies.dotdep = {{ path = \"../dotdep\" }}\n{pkg_hdr}"),
                &d_dot,
                "dotdep",
            ),
            (
                "top_level_dotted_build_dep_path",
                base_ws.to_string(),
                format!("build-dependencies.dotdep.path = \"../dotdep\"\n{pkg_hdr}"),
                &d_dot,
                "dotdep",
            ),
            (
                "target_quoted_eq_dotted_dep_path",
                base_ws.to_string(),
                format!("{pkg_hdr}[target.'cfg(target_os = \"linux\")']\ndependencies.dotdep.path = \"../dotdep\"\n"),
                &d_dot,
                "dotdep",
            ),
            (
                "top_level_target_dotted_dep_path",
                base_ws.to_string(),
                format!("target.'cfg(unix)'.dependencies.dotdep.path = \"../dotdep\"\n{pkg_hdr}"),
                &d_dot,
                "dotdep",
            ),
            // 4. workspace.dependencies dotted
            (
                "workspace_table_dotted_dep_path",
                "[workspace]\nmembers = [\"crates/app\"]\nexclude = [\"crates/wsdot\"]\ndependencies.wsdot.path = \"crates/wsdot\"\n".to_string(),
                format!("dependencies.wsdot.workspace = true\n{pkg_hdr}"),
                &d_wsdot,
                "wsdot",
            ),
            (
                "workspace_table_dotted_dep_inline",
                "[workspace]\nmembers = [\"crates/app\"]\nexclude = [\"crates/wsdot\"]\ndependencies.wsdot = { path = \"crates/wsdot\" }\n".to_string(),
                format!("{pkg_hdr}[dependencies]\nwsdot.workspace = true\n"),
                &d_wsdot,
                "wsdot",
            ),
            (
                "top_level_workspace_dotted_no_header",
                "workspace.members = [\"crates/app\"]\nworkspace.exclude = [\"crates/wsdot\"]\nworkspace.dependencies.wsdot.path = \"crates/wsdot\"\n".to_string(),
                format!("{pkg_hdr}[dependencies]\nwsdot.workspace = true\n"),
                &d_wsdot,
                "wsdot",
            ),
            (
                "top_level_workspace_dotted_str_only_no_header",
                "workspace.resolver = \"2\"\nworkspace.dependencies.wsdot.path = \"crates/wsdot\"\n".to_string(),
                format!("{pkg_hdr}[dependencies]\nwsdot.workspace = true\n"),
                &d_wsdot,
                "wsdot",
            ),
            // 5. dep 이름 dev-dependencies
            (
                "subtable_named_dev_dependencies",
                base_ws.to_string(),
                format!("{pkg_hdr}[dependencies.dev-dependencies]\npath = \"../devdep\"\n"),
                &d_devname,
                "devdep",
            ),
            (
                "inline_named_dev_dependencies",
                base_ws.to_string(),
                format!("{pkg_hdr}[dependencies]\ndev-dependencies = {{ path = \"../devdep\" }}\n"),
                &d_devname,
                "devdep",
            ),
            (
                "top_level_dotted_named_dev_dependencies",
                base_ws.to_string(),
                format!("dependencies.dev-dependencies.path = \"../devdep\"\n{pkg_hdr}"),
                &d_devname,
                "devdep",
            ),
            (
                "target_subtable_named_dev_dependencies",
                base_ws.to_string(),
                format!("{pkg_hdr}[target.'cfg(unix)'.dependencies.dev-dependencies]\npath = \"../devdep\"\n"),
                &d_devname,
                "devdep",
            ),
            (
                "workspace_inherited_named_dev_dependencies",
                format!("{base_ws}[workspace.dependencies]\ndev-dependencies = {{ path = \"crates/devdep\" }}\n"),
                format!("{pkg_hdr}[dependencies]\ndev-dependencies.workspace = true\n"),
                &d_devname,
                "devdep",
            ),
        ];

        for (label, ws_toml, app_toml, target_dir, dir_tail) in cases {
            std::fs::write(ws.join("Cargo.toml"), &ws_toml).unwrap();
            std::fs::write(app.join("Cargo.toml"), &app_toml).unwrap();
            std::fs::write(target_dir.join("src/lib.rs"), "pub fn val() -> u8 { 1 }\n").unwrap();
            std::fs::write(d_unused.join("src/lib.rs"), "pub fn val() -> u8 { 1 }\n").unwrap();

            let mut rr = Vec::new();
            let h0 = buildsig::compute_crate_code_sem_hash_emit(&app, |p| rr.push(p.to_path_buf()));
            for suffix in [
                format!("{dir_tail}/Cargo.toml"),
                format!("{dir_tail}/src/lib.rs"),
            ] {
                assert!(
                    rr.iter()
                        .any(|p| p.to_string_lossy().replace('\\', "/").ends_with(&suffix)),
                    "{label}: missing rerun-if-changed for {suffix}: {rr:?}"
                );
            }

            // 음성 1: 대상 의존 크레이트 주석 및 #[cfg(test)] 전용 수정은 해시 불변
            std::fs::write(
                target_dir.join("src/lib.rs"),
                "// comment only\n#[cfg(test)] fn t() { assert_eq!(1, 1); }\npub fn val() -> u8 { 1 }\n",
            )
            .unwrap();
            assert_eq!(
                h0,
                buildsig::compute_crate_code_sem_hash(&app),
                "{label}: comment/test-only edit in dep must not rotate hash"
            );

            // 음성 2: 미사용 patch/형제 크레이트 수정은 해시 불변
            std::fs::write(d_unused.join("src/lib.rs"), "pub fn val() -> u8 { 99 }\n").unwrap();
            assert_eq!(
                h0,
                buildsig::compute_crate_code_sem_hash(&app),
                "{label}: unused sibling/patch crate edit must not rotate hash"
            );
            std::fs::write(d_unused.join("src/lib.rs"), "pub fn val() -> u8 { 1 }\n").unwrap();

            // 양성: 대상 의존 크레이트 프로덕션 코드 변경 시 해시 즉시 회전
            std::fs::write(target_dir.join("src/lib.rs"), "pub fn val() -> u8 { 9 }\n").unwrap();
            assert_ne!(
                h0,
                buildsig::compute_crate_code_sem_hash(&app),
                "{label}: dep production source edit must rotate code_sem_hash"
            );

            // 원복 대조
            std::fs::write(target_dir.join("src/lib.rs"), "pub fn val() -> u8 { 1 }\n").unwrap();
            assert_eq!(
                h0,
                buildsig::compute_crate_code_sem_hash(&app),
                "{label}: restoring dep source must restore baseline hash"
            );
        }

        // 음성 3: 실제 [dev-dependencies] (인라인·하위 테이블·루트 점 표기·patch 결합) 변경은 프로덕션 해시 불변
        for (neg_label, ws_toml, app_toml, neg_dir) in [
            (
                "real_dev_dependencies_named_dev_dependencies",
                base_ws.to_string(),
                format!("{pkg_hdr}[dev-dependencies]\ndev-dependencies = {{ path = \"../devdep\" }}\n"),
                &d_devname,
            ),
            (
                "real_dev_dependencies_top_level_dotted",
                base_ws.to_string(),
                format!("dev-dependencies.dotdep.path = \"../dotdep\"\n{pkg_hdr}"),
                &d_dot,
            ),
            (
                "real_dev_dependencies_patched_crate",
                format!("{base_ws}[patch.crates-io]\nunused_patch = {{ path = \"crates/unused_patch\" }}\n"),
                format!("{pkg_hdr}[dev-dependencies]\nunused_patch = \"0.1.0\"\n"),
                &d_unused,
            ),
        ] {
            std::fs::write(ws.join("Cargo.toml"), &ws_toml).unwrap();
            std::fs::write(app.join("Cargo.toml"), &app_toml).unwrap();
            std::fs::write(neg_dir.join("src/lib.rs"), "pub fn val() -> u8 { 1 }\n").unwrap();
            let h_neg = buildsig::compute_crate_code_sem_hash(&app);
            std::fs::write(neg_dir.join("src/lib.rs"), "pub fn val() -> u8 { 77 }\n").unwrap();
            assert_eq!(
                h_neg,
                buildsig::compute_crate_code_sem_hash(&app),
                "{neg_label}: dev-dependencies source edit must not rotate production code_sem_hash"
            );
            std::fs::write(neg_dir.join("src/lib.rs"), "pub fn val() -> u8 { 1 }\n").unwrap();
        }

        let _ = std::fs::remove_dir_all(&ws);
    }
}
