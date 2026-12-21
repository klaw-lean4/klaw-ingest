//! 이슈 #15 (`#860` XML 깊이 상한 우회) 재현 시험: DOCTYPE 탐지·깊이 스캐너를 우회해
//! roxmltree 재귀 경로로 들어가면 깊은 중첩이 깊이 상한 오류 대신 스택 넘침으로 프로세스를 중단시킨다.
//! 수정 전에는 이 파일이 스택 오버플로(SIGABRT)로 죽는다.

use std::path::{Path, PathBuf};

fn tmpdir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("klaw-xml-15-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).expect("temp dir");
    p
}

fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, bytes).expect("write");
    p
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

/// 법령 한 건(조문 1개)을 담은 XML. `doctype` 는 XML 선언 바로 뒤, `tail` 은 조문 뒤에 붙인다.
fn law_xml(doctype: &str, tail: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>{doctype}\n<법령><기본정보><법령ID>1</법령ID><법령명_한글>시험법</법령명_한글><법종구분>법률</법종구분><시행일자>20260101</시행일자></기본정보>\n<조문><조문단위><조문번호>1</조문번호><조문여부>조문</조문여부><조문제목>목적</조문제목><조문내용>제1조(목적) 이 법은 시험을 목적으로 한다.</조문내용></조문단위></조문>{tail}</법령>\n"
    )
}

// ---------------------------------------------------------------- 음성 대조 (거부해야 한다)

#[test]
fn misplaced_doctype_does_not_bypass_depth_limit() {
    // 루트 안에 잘못 놓인 DOCTYPE. has_doctype 은 루트 시작에서 멈춰 false 이고, quick-xml 이
    // Event::DocType 을 만나 깊이 검사 없이 roxmltree 로 넘어갔다(#15).
    let d = tmpdir("misplaced-doctype");
    let xml = law_xml("", &format!("{}<!DOCTYPE x>", deep(30_000, "d")));
    let p = write_file(&d, "a.xml", xml.as_bytes());
    match klaw_xml::parse_law_xml(p.to_str().unwrap(), false, None, false) {
        Ok(_) => panic!("깊이 상한 없이 통과했다"),
        Err(e) => assert!(e.contains("deeply"), "깊이 상한 오류가 아니다: {e}"),
    }
}

#[test]
fn doctype_quoted_bracket_does_not_bypass_depth_limit() {
    // 시스템 리터럴 안의 `[` 를 내부 부분집합 시작으로 보면 뒤의 실제 태그를 전부 건너뛰어 깊이를 0으로 잰다.
    let d = tmpdir("quoted-bracket");
    let xml = law_xml("<!DOCTYPE 법령 SYSTEM \"a[\">", &deep(30_000, "d"));
    let p = write_file(&d, "a.xml", xml.as_bytes());
    match klaw_xml::parse_law_xml(p.to_str().unwrap(), false, None, false) {
        Ok(_) => panic!("깊이 상한 없이 통과했다"),
        Err(e) => assert!(e.contains("deeply"), "깊이 상한 오류가 아니다: {e}"),
    }
}

#[test]
fn doc_path_quoted_bracket_doctype_does_not_bypass_depth_limit() {
    // 문서 경로(`--doc`)도 같은 깊이 스캐너를 쓴다.
    let d = tmpdir("doc-quoted-bracket");
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE lawInfo SYSTEM \"a[\">\n<lawInfo><법령명>시험법</법령명>{}</lawInfo>\n",
        deep(30_000, "d")
    );
    let p = write_file(&d, "doc.xml", xml.as_bytes());
    match klaw_xml::kdocs::parse_doc_xml(p.to_str().unwrap(), "lsAbrv") {
        Ok(_) => panic!("깊이 상한 없이 통과했다"),
        Err(e) => assert!(e.contains("deeply"), "깊이 상한 오류가 아니다: {e}"),
    }
}

// ---------------------------------------------------------------- 양성 대조 (통과해야 한다)

#[test]
fn doctype_quoted_bracket_shallow_still_parses() {
    let d = tmpdir("quoted-bracket-shallow");
    let xml = law_xml("<!DOCTYPE 법령 SYSTEM \"a[\">", &deep(200, "d"));
    let p = write_file(&d, "a.xml", xml.as_bytes());
    let law = klaw_xml::parse_law_xml(p.to_str().unwrap(), false, None, false).expect("상한 안의 깊이");
    assert_eq!(law.name, "시험법");
}

#[test]
fn doctype_entity_value_with_fake_tags_does_not_reject_valid_doc() {
    // 엔티티 값 안 `"]>` 뒤의 가짜 태그를 실제 중첩으로 세면 유효한 문서가 깊이 초과로 거부된다.
    let fake = format!("{}", "<a>".repeat(1100));
    let doctype = format!("<!DOCTYPE 법령 [<!ENTITY e \"x ]> {fake}\">]>");
    let d = tmpdir("entity-fake-tags");
    let xml = law_xml(&doctype, &deep(20, "d"));
    let p = write_file(&d, "a.xml", xml.as_bytes());
    let law = klaw_xml::parse_law_xml(p.to_str().unwrap(), false, None, false).expect("유효한 문서가 거부됐다");
    assert_eq!(law.name, "시험법");
}
