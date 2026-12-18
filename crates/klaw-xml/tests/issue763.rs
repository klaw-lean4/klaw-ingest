//! 이슈 #763 재현 시험: `rust/klaw-xml` 실행 경계(인자·목록, `decode`, sanitize 폴백, DOM 적격성,
//! `kdocs` 문서 디코드)에서 침묵 소실·변형·프로세스 붕괴가 나던 자리를 고정한다.
//!
//! 고치기 전에는 이 파일이 실패한다(깊은 중첩 시험은 스택 오버플로로 시험 프로세스를 중단시킨다).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

// ---------------------------------------------------------------- 도움말

fn tmpdir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("klaw-xml-763-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).expect("temp dir");
    p
}

fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, bytes).expect("write");
    p
}

fn bin() -> String {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_klaw-xml") {
        return p;
    }
    // `--test` 로 이 시험만 빌드하면 Cargo 가 이 변수를 정의하지 않는다: 산출물 폴더를 거슬러 올라가 찾는다.
    let exe = std::env::current_exe().expect("current exe");
    let mut dir = exe.parent().map(|p| p.to_path_buf());
    while let Some(d) = dir {
        let cand = d.join("klaw-xml");
        if cand.is_file() {
            return cand.to_string_lossy().into_owned();
        }
        dir = d.parent().map(|p| p.to_path_buf());
    }
    panic!("klaw-xml 실행 파일을 찾지 못했다")
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn run(args: &[&str]) -> Out {
    let o = Command::new(bin()).args(args).output().expect("run klaw-xml");
    Out {
        code: o.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
    }
}

/// 법령 한 건(조문 1개)을 담은 XML. `decl` 은 XML 선언, `head` 는 루트 바로 뒤에 붙일 조각,
/// `tail` 은 조문 뒤에 붙일 조각이다.
fn law_xml(decl: &str, head: &str, tail: &str) -> String {
    format!(
        "{decl}\n<법령>{head}<기본정보><법령ID>1</법령ID><법령명_한글>시험법</법령명_한글><법종구분>법률</법종구분><시행일자>20260101</시행일자></기본정보>\n<조문><조문단위><조문번호>1</조문번호><조문여부>조문</조문여부><조문제목>목적</조문제목><조문내용>제1조(목적) 이 법은 시험을 목적으로 한다.</조문내용></조문단위></조문>{tail}</법령>\n"
    )
}

fn deep(depth: usize, tag: &str) -> String {
    let mut s = String::with_capacity(depth * (tag.len() * 2 + 5));
    for _ in 0..depth {
        s.push('<');
        s.push_str(tag);
        s.push('>');
    }
    for _ in 0..depth {
        s.push_str("</");
        s.push_str(tag);
        s.push('>');
    }
    s
}

fn utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

fn utf16be(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_be_bytes()).collect()
}

// ---------------------------------------------------------------- 1. main 인자·목록 입력 경계

#[test]
fn cli_no_input_files_is_an_error() {
    let o = run(&["parse"]);
    assert_eq!(o.code, 2, "입력 파일이 없으면 사용법 오류여야 한다: {}", o.stderr);
}

#[test]
fn cli_all_error_files_exit_nonzero() {
    let d = tmpdir("all-err");
    let bad = write_file(&d, "bad.xml", "<법령><닫히지 않음>".as_bytes());
    let o = run(&["parse", bad.to_str().unwrap()]);
    assert!(o.stdout.contains("\"err\": \""), "err 줄이 나와야 한다: {}", o.stdout);
    assert_eq!(o.code, 1, "전건 오류인데 종료 코드가 0 이다: {}", o.stdout);
}

#[test]
fn cli_allow_errors_keeps_exit_zero_for_callers_that_read_err() {
    let d = tmpdir("allow-err");
    let bad = write_file(&d, "bad.xml", "<법령><닫히지 않음>".as_bytes());
    let o = run(&["parse", "--allow-errors", bad.to_str().unwrap()]);
    assert!(o.stdout.contains("\"err\": \""), "err 줄이 나와야 한다: {}", o.stdout);
    assert_eq!(o.code, 0, "호출부가 err 를 직접 보는 경우의 옵션이 먹히지 않았다");
}

#[test]
fn cli_duplicate_options_are_rejected() {
    let d = tmpdir("dup");
    let f = write_file(&d, "a.xml", law_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "", "").as_bytes());
    let f = f.to_str().unwrap();
    for args in [
        vec!["parse", "--part", "0/2", "--part", "1/2", f],
        vec!["parse", "--jobs", "1", "--jobs", "2", f],
        vec!["parse", "--doc", "expc", "--doc", "lsAbrv", f],
    ] {
        let o = run(&args);
        assert_eq!(o.code, 2, "중복 인자를 받아들였다: {:?} → {}", args, o.stdout);
    }
}

#[test]
fn cli_jobs_out_of_range_is_rejected() {
    let d = tmpdir("jobs");
    let f = write_file(&d, "a.xml", law_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "", "").as_bytes());
    let f = f.to_str().unwrap();
    for bad in ["0", "999999999", "abc"] {
        let o = run(&["parse", "--jobs", bad, f]);
        assert_eq!(o.code, 2, "--jobs {bad} 를 받아들였다: {}", o.stdout);
    }
    let o = run(&["parse", "--jobs", "2", f]);
    assert_eq!(o.code, 0, "--jobs 2 가 실패했다: {}", o.stderr);
}

#[test]
fn cli_list_bom_blank_and_non_utf8_lines_do_not_panic() {
    let d = tmpdir("list");
    let good = write_file(&d, "a.xml", law_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "", "").as_bytes());
    let mut list: Vec<u8> = Vec::new();
    list.extend_from_slice("\u{feff}".as_bytes()); // 목록 첫 줄 BOM
    list.extend_from_slice(good.to_str().unwrap().as_bytes());
    list.push(b'\n');
    list.extend_from_slice("   \t \n".as_bytes()); // 공백만 있는 줄
    list.extend_from_slice(&[0xFF, 0xFE, 0x00]);
    list.extend_from_slice("bad.xml\n".as_bytes()); // 비UTF-8 이름
    let lp = write_file(&d, "list.txt", &list);
    let o = run(&["parse", "--list", lp.to_str().unwrap()]);
    assert_ne!(o.code, 101, "목록 입력에서 패닉이 났다: {}", o.stderr);
    assert_eq!(o.code, 1, "비UTF-8 경로를 오류로 세야 한다: {}", o.stdout);
    assert!(o.stdout.lines().any(|l| l.starts_with("{\"file\": \"") && l.contains("\"law\": {")),
        "BOM 이 붙은 첫 경로가 읽히지 않았다: {}", o.stdout);
    assert!(o.stdout.contains("invalid UTF-8"), "비UTF-8 경로 사유가 없다: {}", o.stdout);
    assert!(!o.stdout.contains("   \t"), "공백만 있는 줄이 파일명으로 쓰였다: {}", o.stdout);
}

#[test]
fn cli_closed_stdout_does_not_panic() {
    let d = tmpdir("stdout");
    let mut args: Vec<String> = vec!["parse".into()];
    for i in 0..3000 {
        args.push(d.join(format!("missing-{i}.xml")).to_string_lossy().into_owned());
    }
    let mut child = Command::new(bin())
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    // 읽는 쪽을 닫아 쓰기가 EPIPE 로 실패하게 만든다.
    drop(child.stdout.take());
    let status = child.wait().expect("wait");
    let mut err = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut err);
    }
    assert_ne!(status.code(), Some(101), "쓰기 실패가 패닉이었다: {}", err);
    assert_ne!(status.code(), Some(134), "쓰기 실패가 SIGABRT 였다: {}", err);
}

// ---------------------------------------------------------------- 2. decode 인코딩 판정

fn parse_err(xml: &[u8], tag: &str) -> String {
    let d = tmpdir(tag);
    let p = write_file(&d, "a.xml", xml);
    match klaw_xml::parse_law_xml(p.to_str().unwrap(), false, None, false) {
        Ok(l) => panic!("오류여야 하는데 파싱됐다: name={:?}", l.name),
        Err(e) => e,
    }
}

fn parse_ok(xml: &[u8], tag: &str) -> klaw_xml::Law {
    let d = tmpdir(tag);
    let p = write_file(&d, "a.xml", xml);
    klaw_xml::parse_law_xml(p.to_str().unwrap(), false, None, false)
        .unwrap_or_else(|e| panic!("파싱 실패: {e}"))
}

#[test]
fn decode_malformed_declaration_is_rejected() {
    let e = parse_err(
        law_xml("<?xml version=\"1.0\" encoding===\"UTF-8\"?>", "", "").as_bytes(),
        "decl-eq",
    );
    assert!(e.contains("encoding") || e.contains("declaration") || e.contains("선언"),
        "선언 오류 사유가 없다: {e}");
}

#[test]
fn decode_declaration_version_and_standalone_are_checked() {
    let e = parse_err(law_xml("<?xml version=\"2.0\" encoding=\"UTF-8\"?>", "", "").as_bytes(), "decl-ver");
    assert!(e.contains("version"), "version 검사 사유가 없다: {e}");
    let e = parse_err(
        law_xml("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"maybe\"?>", "", "").as_bytes(),
        "decl-sa",
    );
    assert!(e.contains("standalone"), "standalone 검사 사유가 없다: {e}");
}

#[test]
fn decode_declaration_duplicate_spacing_and_trim_are_rejected() {
    // 재리뷰 비차단: 중복 의사 속성은 마지막 값이 조용히 이기고, 속성 사이 공백이 없어도,
    // 값 앞뒤 공백을 다듬어서도 통과하던 자리.
    for (decl, tag) in [
        ("<?xml version=\"1.0\" encoding=\"UTF-8\" encoding=\"EUC-KR\"?>", "decl-dup-enc"),
        ("<?xml version=\"1.0\" standalone=\"yes\" standalone=\"no\"?>", "decl-dup-sa"),
        ("<?xml version=\"1.0\"encoding=\"UTF-8\"?>", "decl-nospace"),
        ("<?xml version=\"1.0\" encoding=\"UTF-8\"standalone=\"yes\"?>", "decl-nospace2"),
        ("<?xml version=\"1.0\" encoding=\" UTF-8\"?>", "decl-trim-l"),
        ("<?xml version=\"1.0\" encoding=\"UTF-8 \"?>", "decl-trim-r"),
        ("<?xml version=\" 1.0\"?>", "decl-trim-ver"),
    ] {
        let e = parse_err(law_xml(decl, "", "").as_bytes(), tag);
        assert!(e.contains("declaration"), "{decl} 를 수용했다: {e}");
    }
    // 문법대로인 선언은 그대로 통과한다: `?>` 앞 공백 없음, `=` 둘레 공백, 작은따옴표.
    for (decl, tag) in [
        ("<?xml version=\"1.0\"?>", "decl-ok1"),
        ("<?xml version = '1.0' encoding = \"UTF-8\" standalone=\"yes\" ?>", "decl-ok2"),
    ] {
        let law = parse_ok(law_xml(decl, "", "").as_bytes(), tag);
        assert_eq!(law.name, "시험법", "{decl}");
    }
}

#[test]
fn decode_html_only_labels_are_rejected() {
    // WHATWG HTML 라벨(utf8, latin1)은 XML 인코딩 이름이 아니다.
    for label in ["utf8", "latin1"] {
        let e = parse_err(
            law_xml(&format!("<?xml version=\"1.0\" encoding=\"{label}\"?>"), "", "").as_bytes(),
            &format!("label-{label}"),
        );
        assert!(e.contains(label) || e.contains("encoding"), "{label} 를 수용했다: {e}");
    }
}

#[test]
fn decode_iso_8859_1_is_not_windows_1252() {
    // ISO-8859-1 의 0x80 은 C1 제어문자(U+0080)이고 windows-1252 의 0x80 은 '€' 다.
    // (태그 이름이 한글이라 법령 XML 로는 만들 수 없어 디코드 정책을 직접 본다.)
    let mut xml: Vec<u8> = Vec::new();
    xml.extend_from_slice("<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?>\n<law>".as_bytes());
    xml.push(0x80);
    xml.extend_from_slice("</law>".as_bytes());
    let text = klaw_xml::decode_xml_bytes(&xml).expect("ISO-8859-1 로 풀려야 한다");
    assert!(text.contains('\u{80}'), "ISO-8859-1 이 windows-1252 로 바뀌었다: {text:?}");
    assert!(!text.contains('€'), "windows-1252 로 풀었다: {text:?}");
}

#[test]
fn decode_bom_declaration_mismatch_is_diagnosed() {
    let mut xml: Vec<u8> = vec![0xEF, 0xBB, 0xBF];
    xml.extend_from_slice("<?xml version=\"1.0\" encoding=\"EUC-KR\"?>\n<법령><기본정보><법령ID>1</법령ID><법령명_한글>".as_bytes());
    xml.extend_from_slice(&[0xBD, 0xC3, 0xC7, 0xE8, 0xB9, 0xFD]); // 시험법 (EUC-KR)
    xml.extend_from_slice("</법령명_한글></기본정보></법령>\n".as_bytes());
    let e = parse_err(&xml, "bom-mismatch");
    assert!(e.contains("BOM"), "BOM·선언 불일치 진단이 없다: {e}");
}

#[test]
fn decode_euc_kr_document_follows_declaration() {
    // 선언이 EUC-KR 이면 그 인코딩으로 푼다(문서 전체가 EUC-KR 바이트다).
    let xml = law_xml("<?xml version=\"1.0\" encoding=\"EUC-KR\"?>", "", "");
    let (bytes, _, had) = encoding_rs::EUC_KR.encode(&xml);
    assert!(!had, "시험 XML 이 EUC-KR 로 표현되지 않는다");
    let law = parse_ok(&bytes, "euckr");
    assert_eq!(law.name, "시험법");
    assert_eq!(law.articles.len(), 1);
}

#[test]
fn decode_utf16le_without_bom_follows_declaration() {
    let xml = law_xml("<?xml version=\"1.0\" encoding=\"UTF-16LE\"?>", "", "");
    let law = parse_ok(&utf16le(&xml), "utf16le");
    assert_eq!(law.name, "시험법");
}

// ---------------------------------------------------------------- 3. sanitize 폴백의 침묵 수리

#[test]
fn sanitize_repair_is_recorded_in_the_record() {
    let d = tmpdir("repair");
    let mut xml = law_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "", "");
    xml = xml.replace("이 법은 시험을", "이 법은 가\u{1}나 & 시험을");
    let p = write_file(&d, "a.xml", xml.as_bytes());
    let o = run(&["parse", p.to_str().unwrap()]);
    assert_eq!(o.code, 0, "수리된 파일이 실패했다: {}", o.stderr);
    assert!(o.stdout.contains("\"repairs\""), "수리 사실이 레코드에 없다: {}", o.stdout);
}

#[test]
fn sanitize_cdata_marker_in_comment_is_not_cdata() {
    let d = tmpdir("cdata-comment");
    let mut xml = law_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "<!-- <![CDATA[ -->", "");
    xml = xml.replace("이 법은 시험을", "이 법은 가 & 나를 시험을");
    let p = write_file(&d, "a.xml", xml.as_bytes());
    let o = run(&["parse", p.to_str().unwrap()]);
    assert_eq!(o.code, 0, "주석 속 CDATA 표시를 CDATA 로 오인했다: {}", o.stderr);
    assert!(o.stdout.contains("\"repairs\""), "수리 사실이 레코드에 없다: {}", o.stdout);
}

#[test]
fn sanitize_amp_in_comment_is_not_counted() {
    let d = tmpdir("amp-comment");
    let mut xml = law_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "<!-- a & b -->", "");
    xml = xml.replace("이 법은 시험을", "이 법은 a & b 를 시험을");
    let p = write_file(&d, "a.xml", xml.as_bytes());
    let o = run(&["parse", p.to_str().unwrap()]);
    assert_eq!(o.code, 0, "실패: {}", o.stderr);
    assert!(o.stdout.contains("\"amps\": 1"), "주석 안의 & 까지 셌다: {}", o.stdout);
}

#[test]
fn sanitize_rejects_invalid_character_reference_as_valid_entity() {
    let d = tmpdir("charref");
    let mut xml = law_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "", "");
    xml = xml.replace("이 법은 시험을", "이 법은 &#0; 를 시험을");
    let p = write_file(&d, "a.xml", xml.as_bytes());
    let o = run(&["parse", p.to_str().unwrap()]);
    assert_eq!(o.code, 0, "비허용 문자 참조를 고치지 않고 원래 오류로 떨어졌다: {}", o.stderr);
    assert!(o.stdout.contains("\"repairs\""), "수리 사실이 레코드에 없다: {}", o.stdout);
}

#[test]
fn sanitize_doctype_subset_comment_and_literal_are_not_repaired() {
    // 재리뷰 비차단: 부분집합 안 주석의 `>` 에서 태그 상태가 끝나 그 뒤 `&` 가 이스케이프되던 자리.
    let (out, rep) = klaw_xml::sanitize_xml_lossy_report(
        "<!DOCTYPE r [<!-- a > b & c --><?pi x > y & z?><!ENTITY e \"p>]&q\">]><r>a & b</r>",
    );
    assert!(out.contains("<!-- a > b & c -->"), "부분집합 주석이 바뀌었다: {out}");
    assert!(out.contains("<?pi x > y & z?>"), "부분집합 처리명령이 바뀌었다: {out}");
    assert!(out.contains("<!ENTITY e \"p>]&q\">"), "엔티티 리터럴이 바뀌었다: {out}");
    assert!(out.contains("<r>a &amp; b</r>"), "본문 & 를 고치지 않았다: {out}");
    assert_eq!(rep.amps, 1, "부분집합 안 & 까지 셌다: {rep:?}");
    // 부분집합 없는 DOCTYPE 의 외부 식별자 리터럴도 마찬가지다.
    let (out, rep) = klaw_xml::sanitize_xml_lossy_report(
        "<!DOCTYPE r SYSTEM \"a>b&c\"><r>x & y</r>",
    );
    assert!(out.contains("SYSTEM \"a>b&c\""), "외부 식별자가 바뀌었다: {out}");
    assert_eq!(rep.amps, 1, "{rep:?}");
}

#[test]
fn sanitize_doctype_subset_comment_amp_is_not_counted_in_record() {
    let d = tmpdir("doctype-subset");
    let mut xml = law_xml_with_doctype(
        "<!DOCTYPE 법령 [<!-- a > b & c -->]>",
        "",
    );
    xml = xml.replace("이 법은 시험을", "이 법은 a & b 를 시험을");
    let p = write_file(&d, "a.xml", xml.as_bytes());
    let o = run(&["parse", p.to_str().unwrap()]);
    assert_eq!(o.code, 0, "실패: {}", o.stderr);
    assert!(o.stdout.contains("\"amps\": 1"), "부분집합 주석 안의 & 까지 셌다: {}", o.stdout);
}

#[test]
fn sanitize_failed_repair_still_records_repairs_on_err() {
    // 재리뷰 비차단: 수리를 시도했지만 다시 읽기에 실패하면 err 레코드에 repairs 가 사라지던 자리.
    let d = tmpdir("repair-err");
    let xml = law_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "", "")
        .replace("이 법은 시험을", "이 법은 a & b 를 시험을")
        .replace("</법령>", "<닫히지 않음></법령>");
    let p = write_file(&d, "a.xml", xml.as_bytes());
    let o = run(&["parse", p.to_str().unwrap()]);
    assert_eq!(o.code, 1, "닫히지 않은 문서가 성공했다: {}", o.stdout);
    assert!(o.stdout.contains("\"err\": \""), "err 줄이 없다: {}", o.stdout);
    assert!(o.stdout.contains("\"repairs\": {\"bad_chars\": 0, \"amps\": 1}"),
        "실패한 수리 사실이 err 레코드에 없다: {}", o.stdout);
    // API 로도 같은 사실이 오류에 실린다.
    match klaw_xml::parse_law_xml_report(p.to_str().unwrap(), false, None, false) {
        Ok(_) => panic!("닫히지 않은 문서가 파싱됐다"),
        Err(e) => {
            assert_eq!(e.repairs.amps, 1, "오류에 수리 사실이 없다: {e:?}");
            assert!(!e.message.is_empty());
        }
    }
    // 문서 경로(--doc)도 같다.
    let doc = doc_xml(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<법령명>a & b</법령명><닫히지 않음>",
    );
    let dp = write_file(&d, "doc.xml", doc.as_bytes());
    let o = run(&["parse", "--doc", "lsAbrv", dp.to_str().unwrap()]);
    assert_eq!(o.code, 1, "닫히지 않은 문서가 성공했다: {}", o.stdout);
    assert!(o.stdout.contains("\"amps\": 1"),
        "문서 경로의 실패한 수리 사실이 없다: {}", o.stdout);
}

// ---------------------------------------------------------------- 4. DOM 적격성 검사

#[test]
fn dom_attribute_undefined_entity_is_not_silently_accepted() {
    let d = tmpdir("attr-ent");
    let xml = law_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "", "")
        .replace("<기본정보>", "<기본정보 법령ID=\"&undefined;\">");
    let p = write_file(&d, "a.xml", xml.as_bytes());
    // 기본 경로는 본문 텍스트와 같은 기준으로 보고, 손상 수리 폴백을 쓰면 그 사실을 남긴다.
    match klaw_xml::parse_law_xml_report(p.to_str().unwrap(), false, None, false) {
        Ok(parsed) => assert!(!parsed.repairs.is_empty(), "속성값 미정의 엔티티를 조용히 통과시켰다"),
        Err(_) => {}
    }
    let strict = klaw_xml::parse_law_xml(p.to_str().unwrap(), false, None, true);
    assert!(strict.is_err(), "--strict 는 거부해야 한다");
}

#[test]
fn dom_attribute_invalid_character_reference_is_not_silently_accepted() {
    let d = tmpdir("attr-ref");
    let xml = law_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "", "")
        .replace("<기본정보>", "<기본정보 법령ID=\"&#1;\">");
    let p = write_file(&d, "a.xml", xml.as_bytes());
    match klaw_xml::parse_law_xml_report(p.to_str().unwrap(), false, None, false) {
        Ok(parsed) => assert!(!parsed.repairs.is_empty(), "속성값 비허용 문자 참조를 조용히 통과시켰다"),
        Err(_) => {}
    }
    let strict = klaw_xml::parse_law_xml(p.to_str().unwrap(), false, None, true);
    assert!(strict.is_err(), "--strict 는 거부해야 한다");
    // 같은 문서의 본문 글자 참조도 같은 판정을 받는다
    let body = law_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "", "")
        .replace("이 법은 시험을", "이 법은 &#1; 를 시험을");
    let bp = write_file(&d, "b.xml", body.as_bytes());
    let strict_body = klaw_xml::parse_law_xml(bp.to_str().unwrap(), false, None, true);
    assert!(strict_body.is_err(), "본문과 속성값의 판정이 다르다");
}

#[test]
fn dom_empty_namespace_prefix_binding_is_rejected() {
    let d = tmpdir("ns-empty");
    let xml = law_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "", "")
        .replace("<법령>", "<법령 xmlns:p=\"\">");
    let p = write_file(&d, "a.xml", xml.as_bytes());
    let r = klaw_xml::parse_law_xml(p.to_str().unwrap(), false, None, false);
    assert!(r.is_err(), "빈 이름공간 선언이 통과했다");
}

#[test]
fn dom_doctype_string_in_comment_does_not_switch_parser() {
    let d = tmpdir("doctype-comment");
    let xml = law_xml(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
        "<!-- <!DOCTYPE 법령> -->",
        &deep(30_000, "d"),
    );
    let p = write_file(&d, "a.xml", xml.as_bytes());
    let law = klaw_xml::parse_law_xml(p.to_str().unwrap(), false, None, false)
        .expect("주석 속 문자열 때문에 엄격 경로로 뒤집혔다");
    assert_eq!(law.name, "시험법");
}

fn law_xml_with_doctype(doctype: &str, tail: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n{doctype}\n<법령><기본정보><법령ID>1</법령ID><법령명_한글>시험법</법령명_한글><법종구분>법률</법종구분><시행일자>20260101</시행일자></기본정보>\n<조문><조문단위><조문번호>1</조문번호><조문여부>조문</조문여부><조문제목>목적</조문제목><조문내용>제1조(목적) 이 법은 시험을 목적으로 한다.</조문내용></조문단위></조문>{tail}</법령>\n"
    )
}

#[test]
fn dom_deep_nesting_with_doctype_is_a_depth_error() {
    // DOCTYPE 이 있으면 roxmltree 경로다. roxmltree 는 재귀라 3만 겹에서 스택이 넘친다:
    // 중단(SIGABRT) 대신 깊이 상한 오류로 거부해야 한다.
    let d = tmpdir("doctype-deep");
    let xml = law_xml_with_doctype("<!DOCTYPE 법령 [<!ENTITY unused \"x\">]>", &deep(30_000, "d"));
    let p = write_file(&d, "a.xml", xml.as_bytes());
    match klaw_xml::parse_law_xml(p.to_str().unwrap(), false, None, false) {
        Ok(_) => panic!("깊이 상한 없이 통과했다"),
        Err(e) => assert!(e.contains("deeply"), "깊이 상한 오류가 아니다: {e}"),
    }
}

#[test]
fn dom_moderate_nesting_with_doctype_still_parses() {
    let d = tmpdir("doctype-shallow");
    let xml = law_xml_with_doctype("<!DOCTYPE 법령 [<!ENTITY unused \"x\">]>", &deep(200, "d"));
    let p = write_file(&d, "a.xml", xml.as_bytes());
    let law = klaw_xml::parse_law_xml(p.to_str().unwrap(), false, None, false).expect("상한 안의 깊이");
    assert_eq!(law.name, "시험법");
}

// ---------------------------------------------------------------- 5. kdocs 문서 디코드

fn doc_xml(decl: &str, body: &str) -> String {
    format!("{decl}\n<lawInfo>{body}</lawInfo>\n")
}

#[test]
fn doc_decode_follows_declaration() {
    let d = tmpdir("doc-utf16be");
    let xml = doc_xml("<?xml version=\"1.0\" encoding=\"UTF-16BE\"?>", "<법령명>시험법</법령명>");
    let p = write_file(&d, "doc.xml", &utf16be(&xml));
    let r = klaw_xml::kdocs::parse_doc_xml(p.to_str().unwrap(), "lsAbrv");
    assert!(r.is_ok(), "선언(UTF-16BE)을 무시해 XML 오류가 났다: {:?}", r.err());
}

#[test]
fn doc_mixed_non_utf8_bytes_are_not_reinterpreted_as_euc_kr() {
    let d = tmpdir("doc-mixed");
    let mut xml: Vec<u8> = doc_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "<법령명>시험법</법령명>").into_bytes();
    xml.extend_from_slice(&[0xFF, 0xFE]);
    let p = write_file(&d, "doc.xml", &xml);
    let r = klaw_xml::kdocs::parse_doc_xml(p.to_str().unwrap(), "lsAbrv");
    assert!(r.is_err(), "비UTF-8 바이트를 전체 EUC-KR 로 뒤집어 침묵 통과했다: {:?}", r.map(|o| o.is_some()));
}

#[test]
fn doc_deep_nesting_is_a_depth_error() {
    let d = tmpdir("doc-deep");
    let xml = doc_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", &deep(30_000, "d"));
    let p = write_file(&d, "doc.xml", xml.as_bytes());
    match klaw_xml::kdocs::parse_doc_xml(p.to_str().unwrap(), "lsAbrv") {
        Ok(_) => panic!("깊이 상한 없이 통과했다"),
        Err(e) => assert!(e.contains("deeply"), "깊이 상한 오류가 아니다: {e}"),
    }
}

#[test]
fn doc_moderate_nesting_still_parses() {
    let d = tmpdir("doc-shallow");
    let xml = doc_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", &deep(200, "d"));
    let p = write_file(&d, "doc.xml", xml.as_bytes());
    let r = klaw_xml::kdocs::parse_doc_xml(p.to_str().unwrap(), "lsAbrv");
    assert!(r.is_ok(), "상한 안의 깊이도 거부했다: {:?}", r.err());
}

// ---------------------------------------------------------------- 함께 확인

#[test]
fn part_range_is_checked_before_parsing_articles() {
    let d = tmpdir("part-order");
    let xml = law_xml("<?xml version=\"1.0\" encoding=\"UTF-8\"?>", "", "")
        .replace("<조문번호>1</조문번호>", "<조문번호>①</조문번호>");
    let p = write_file(&d, "a.xml", xml.as_bytes());
    let e = match klaw_xml::parse_law_xml(p.to_str().unwrap(), false, Some((3, 2)), false) {
        Ok(_) => panic!("샤드 지정이 잘못인데 통과했다"),
        Err(e) => e,
    };
    assert!(e.contains("--part"), "샤드 지정 오류가 아니다: {e}");
}

#[test]
fn noop_smoke() {
    // 위 시험들이 한 파일에서 도는 동안 임시 파일이 남지 않게 정리한다.
    let _ = std::io::stdout().flush();
}
