//! klaw-xml parse [--ctx] [--strict] [--doc KIND] [--part K/N] [--jobs N] [--allow-errors] [--list FILE] FILE...
//!
//! 파일마다 한 줄 JSON: {"file": 경로, "law": dict 또는 null, "err": 문자열 또는 null}.
//! 손상 수리(제어문자 제거, 맨 `&` 이스케이프)가 일어난 줄에는 `"repairs": {"bad_chars": N, "amps": M}` 이 붙는다.
//! 수리 후에도 다시 읽기에 실패한 `err` 줄에도 붙는다.
//! 출력 순서는 입력 순서와 같다. 파일을 창(256개) 단위로 나눠 병렬로 읽고 바로 내보내므로
//! 말뭉치 전체를 메모리에 들고 있지 않는다.
//!
//! 종료 코드: 0 = 전건 성공, 1 = 한 건 이상 `err`(수리된 줄은 성공으로 센다), 2 = 인자 오류.
//! `--allow-errors` 는 호출부가 줄마다 `err` 를 직접 볼 때 쓴다(그때는 오류가 있어도 0).
//! 입력 파일이 하나도 없거나 목록이 비면 착수하지 않고 2로 끝난다(#763).

use klaw_xml::kdocs::parse_doc_xml_report;
use klaw_xml::{json_str, kdocs, parse_law_xml_report, write_law, Repairs};
use rayon::prelude::*;
use std::io::{BufRead, Write};

const WINDOW: usize = 256;
/// 스레드 수 상한. 이보다 크면 실수(또는 장난)로 보고 거부한다.
const MAX_JOBS: usize = 1024;

fn usage() -> ! {
    eprintln!("usage: klaw-xml parse [--ctx] [--strict] [--doc KIND] [--part K/N] [--jobs N] [--allow-errors] [--list FILE] FILE...");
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

fn main() {
    let mut args = std::env::args_os().skip(1);
    let cmd = args.next().and_then(|a| a.into_string().ok());
    if cmd.as_deref() != Some("parse") {
        usage();
    }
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
                // `std::env::args()` 는 여기서 패닉한다. 경로로 받아 오류 줄로 낸다.
                files.push(Input::Bad(os.to_string_lossy().into_owned(), "invalid UTF-8 in path"));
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
                let v = args.next().and_then(|v| v.into_string().ok()).unwrap_or_else(|| usage());
                if !kdocs::is_valid_doc(&v) {
                    eprintln!("unknown --doc kind: {} (expected one of: {})", v, kdocs::KINDS.join(", "));
                    std::process::exit(2);
                }
                doc = Some(v);
            }
            "--part" => {
                if part.is_some() {
                    usage_msg("--part given twice");
                }
                let v = args.next().and_then(|v| v.into_string().ok()).unwrap_or_else(|| usage());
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
                let v = args.next().and_then(|v| v.into_string().ok()).unwrap_or_else(|| usage());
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
                let p = args.next().and_then(|v| v.into_string().ok()).unwrap_or_else(|| usage());
                let rd: Box<dyn BufRead> = if p == "-" {
                    Box::new(std::io::BufReader::new(std::io::stdin()))
                } else {
                    Box::new(std::io::BufReader::new(std::fs::File::open(&p).unwrap_or_else(|e| {
                        eprintln!("{}: {}", p, e);
                        std::process::exit(2)
                    })))
                };
                read_list(rd, &mut files);
            }
            "--" => {
                for a in args.by_ref() {
                    match a.into_string() {
                        Ok(s) => files.push(Input::Path(s)),
                        Err(os) => files.push(Input::Bad(os.to_string_lossy().into_owned(), "invalid UTF-8 in path")),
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
        .num_threads(jobs.unwrap_or(0))
        .build()
        .unwrap_or_else(|e| {
            eprintln!("klaw-xml: cannot build a thread pool: {e}");
            std::process::exit(2)
        });
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    let mut failed = 0usize;
    for win in files.chunks(WINDOW) {
        let lines: Vec<(String, bool)> = pool.install(|| {
            win.par_iter()
                .map(|f| match f {
                    Input::Bad(name, why) => {
                        let mut s = String::from("{\"file\": ");
                        json_str(&mut s, name);
                        s.push_str(", \"law\": null, \"err\": ");
                        json_str(&mut s, why);
                        s.push_str("}\n");
                        (s, true)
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
        // 출력이 닫혔거나(EPIPE) 디스크가 찼으면 패닉 대신 사유를 남기고 멈춘다.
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
            Err(_) => files.push(Input::Bad(String::from_utf8_lossy(line).into_owned(), "invalid UTF-8 in path")),
        }
    }
}

fn one_file(f: &str, doc: Option<&str>, ctx: bool, part: Option<(i64, i64)>, strict: bool) -> (String, bool) {
    let mut s = String::from("{\"file\": ");
    json_str(&mut s, f);
    let (law_out, err, repairs): (Option<String>, Option<String>, Repairs) = if let Some(d) = doc {
        match parse_doc_xml_report(f, d) {
            Ok((law, rep)) => (law.map(|l| {
                let mut b = String::new();
                write_law(&mut b, &l);
                b
            }), None, rep),
            Err(e) => (None, Some(e.message), e.repairs),
        }
    } else {
        match parse_law_xml_report(f, ctx, part, strict) {
            Ok(p) => {
                let mut b = String::new();
                write_law(&mut b, &p.law);
                (Some(b), None, p.repairs)
            }
            Err(e) => (None, Some(e.message), e.repairs),
        }
    };
    match law_out {
        Some(b) => {
            s.push_str(", \"law\": ");
            s.push_str(&b);
        }
        None => s.push_str(", \"law\": null"),
    }
    let failed = match err {
        Some(e) => {
            s.push_str(", \"err\": ");
            json_str(&mut s, &e);
            true
        }
        None => {
            s.push_str(", \"err\": null");
            false
        }
    };
    // 수리 후에도 실패한 줄에도 수리 사실을 남긴다.
    if !repairs.is_empty() {
        s.push_str(&format!(
            ", \"repairs\": {{\"bad_chars\": {}, \"amps\": {}}}",
            repairs.bad_chars, repairs.amps
        ));
    }
    s.push_str("}\n");
    (s, failed)
}
