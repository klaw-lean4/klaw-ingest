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


// ------------------------------------------------- Round 1/2 차단·비차단 해소 (#15)

fn expect_depth_err(tag: &str, xml: &str) {
    let d = tmpdir(tag);
    let p = write_file(&d, "a.xml", xml.as_bytes());
    match klaw_xml::parse_law_xml(p.to_str().unwrap(), false, None, false) {
        Ok(_) => panic!("깊이 상한 없이 통과했다: {tag}"),
        Err(e) => assert!(e.contains("deeply"), "깊이 상한 오류가 아니다({tag}): {e}"),
    }
}

fn expect_ok(tag: &str, xml: &str) {
    let d = tmpdir(tag);
    let p = write_file(&d, "a.xml", xml.as_bytes());
    let law = klaw_xml::parse_law_xml(p.to_str().unwrap(), false, None, false)
        .unwrap_or_else(|e| panic!("유효한 문서가 거부됐다({tag}): {e}"));
    assert_eq!(law.name, "시험법", "{tag}");
}

#[test]
fn referenced_entity_markup_does_not_bypass_depth_limit() {
    // BLK-1: 엔티티 값 안 중첩은 따옴표 안이라 태그로 세지 않지만 참조되면 실제 요소가 된다.
    let doctype = format!("<!DOCTYPE 법령 [<!ENTITY e \"{}\">]>", deep(30_000, "d"));
    expect_depth_err("entity-deep", &law_xml(&doctype, "&e;"));
    // 엔티티 체인(a -> b)도 합산한다.
    let doctype = format!(
        "<!DOCTYPE 법령 [<!ENTITY a \"<x>&b;</x>\"><!ENTITY b \"{}\">]>",
        deep(2_000, "d")
    );
    expect_depth_err("entity-chain", &law_xml(&doctype, "&a;"));
    // 참조 지점의 실제 중첩과 엔티티 확장 깊이의 합이 상한을 넘으면 거부한다.
    let doctype = format!("<!DOCTYPE 법령 [<!ENTITY e \"{}\">]>", deep(600, "d"));
    let tail = format!("{}&e;{}", "<d>".repeat(600), "</d>".repeat(600));
    expect_depth_err("entity-sum", &law_xml(&doctype, &tail));
}

#[test]
fn referenced_entity_within_limit_and_unreferenced_still_parse() {
    // 양성: 상한 안 참조는 확장돼 통과하고, 미참조 깊은 엔티티는 세지 않는다.
    let doctype = format!("<!DOCTYPE 법령 [<!ENTITY e \"{}\">]>", deep(200, "d"));
    expect_ok("entity-shallow", &law_xml(&doctype, "&e;"));
    let doctype = format!("<!DOCTYPE 법령 [<!ENTITY e \"{}\">]>", deep(30_000, "d"));
    expect_ok("entity-unref", &law_xml(&doctype, &deep(20, "d")));
}

#[test]
fn subset_decl_quote_does_not_swallow_body() {
    // BLK-3: ELEMENT/ATTLIST/NOTATION 선언은 roxmltree 가 따옴표를 보지 않고 첫 `>` 에서
    // 끝낸다. 스캐너가 따옴표를 따라가면 뒤 본문 전체가 깊이 계산에서 사라진다.
    for (tag, decl) in [
        ("attlist", "<!ATTLIST a b \">"),
        ("element", "<!ELEMENT a \">"),
        ("notation", "<!NOTATION a \">"),
    ] {
        let doctype = format!("<!DOCTYPE 법령 [{decl}]>");
        expect_depth_err(tag, &law_xml(&doctype, &deep(30_000, "d")));
    }
    // 양성: 정상 ATTLIST 선언은 그대로 통과한다.
    expect_ok(
        "attlist-ok",
        &law_xml("<!DOCTYPE 법령 [<!ATTLIST 법령 a CDATA \"x\">]>", &deep(20, "d")),
    );
}

#[test]
fn doc_sanitize_reparse_checks_depth() {
    // BLK-2: 깨진 주석 닫힘이 sanitize 로 복원되면 주석에 묶여 있던 깊은 중첩이
    // 실물화된다. 수리본 재파싱 전에 깊이를 다시 재야 한다.
    let d = tmpdir("doc-sanitize-deep");
    let xml = format!(
        "<!-- --\u{1}><lawInfo><법령명>시험법</법령명>{}</lawInfo><!-- -->",
        deep(30_000, "d")
    );
    let p = write_file(&d, "doc.xml", xml.as_bytes());
    match klaw_xml::kdocs::parse_doc_xml(p.to_str().unwrap(), "lsAbrv") {
        Ok(_) => panic!("수리본 깊이 검사 없이 통과했다"),
        Err(e) => assert!(e.contains("deeply"), "깊이 상한 오류가 아니다: {e}"),
    }
    // 양성: 얕은 수리본은 종전처럼 수리해 통과한다.
    let d = tmpdir("doc-sanitize-shallow");
    let xml = format!(
        "<!-- --\u{1}><lawInfo><법령명>시험법</법령명>{}</lawInfo><!-- -->",
        deep(20, "d")
    );
    let p = write_file(&d, "doc.xml", xml.as_bytes());
    assert!(klaw_xml::kdocs::parse_doc_xml(p.to_str().unwrap(), "lsAbrv").is_ok());
}

#[test]
fn depth_boundary_1024_passes_1025_rejected() {
    // NB-2: 상한 경계 양성/음성 쌍. tail 은 법령(깊이 1) 안에 붙으므로
    // deep(1023) 이 총 1024, deep(1024) 가 총 1025 다. DOCTYPE 으로 roxmltree 경로를 강제한다.
    expect_ok("boundary-1024", &law_xml("<!DOCTYPE 법령>", &deep(1023, "d")));
    expect_depth_err("boundary-1025", &law_xml("<!DOCTYPE 법령>", &deep(1024, "d")));
}

#[test]
fn subset_comment_pi_and_single_quote_branches() {
    // NB-1: 내부 부분집합 주석·PI 안의 따옴표/대괄호, 단일 따옴표 리터럴 분기.
    // 음성: 스캐너가 본문을 삼키면 깊은 중첩이 통과한다.
    expect_depth_err(
        "subset-comment",
        &law_xml("<!DOCTYPE 법령 [<!-- \" [ -->]>", &deep(30_000, "d")),
    );
    expect_depth_err(
        "subset-pi",
        &law_xml("<!DOCTYPE 법령 [<?pi \" [ ?>]>", &deep(30_000, "d")),
    );
    expect_depth_err(
        "single-quote-bracket",
        &law_xml("<!DOCTYPE 법령 SYSTEM 'a['>", &deep(30_000, "d")),
    );
    // 양성: 같은 선언에 얕은 본문은 통과한다.
    expect_ok(
        "subset-comment-ok",
        &law_xml("<!DOCTYPE 법령 [<!-- \" [ -->]>", &deep(20, "d")),
    );
    expect_ok(
        "subset-pi-ok",
        &law_xml("<!DOCTYPE 법령 [<?pi \" [ ?>]>", &deep(20, "d")),
    );
    expect_ok(
        "single-quote-ok",
        &law_xml("<!DOCTYPE 법령 SYSTEM 'a['>", &deep(20, "d")),
    );
}


#[test]
fn unicode_entity_name_does_not_bypass_depth_limit() {
    // cue 검증 BLK: 엔티티 이름은 XML Name이라 한글을 포함할 수 있다. 참조 스캔이
    // ASCII로만 자르면 선언은 모아 놓고 참조를 못 찾아 확장이 깊이에서 빠진다.
    let doctype = format!("<!DOCTYPE 법령 [<!ENTITY 깊은 \"{}\">]>", deep(30_000, "d"));
    expect_depth_err("entity-unicode-name", &law_xml(&doctype, "&깊은;"));
    // 양성: 상한 안 유니코드 이름 참조는 통과한다.
    let doctype = format!("<!DOCTYPE 법령 [<!ENTITY 깊은 \"{}\">]>", deep(200, "d"));
    expect_ok("entity-unicode-shallow", &law_xml(&doctype, "&깊은;"));
}

#[test]
fn entity_cycle_and_mixed_quotes_still_parse() {
    // validNB: 자기 순환·상호 순환 엔티티는 roxmltree가 확장하지 않고 글자로 남긴다.
    // 스캐너가 순환에서 무한히 돌거나 깊이 오류로 거부하면 안 된다.
    expect_ok(
        "entity-self-cycle",
        &law_xml("<!DOCTYPE 법령 [<!ENTITY e \"<z>&e;</z>\">]>", "&e;"),
    );
    expect_ok(
        "entity-mutual-cycle",
        &law_xml(
            "<!DOCTYPE 법령 [<!ENTITY a \"<x>&b;</x>\"><!ENTITY b \"<y>&a;</y>\">]>",
            "&a;",
        ),
    );
    // validNB: 반대 따옴표가 리터럴 안에 든 경우도 스캐너가 리터럴을 끝내지 않는다.
    expect_depth_err(
        "mixed-quote-bracket",
        &law_xml("<!DOCTYPE 법령 SYSTEM \"a'b[\">", &deep(30_000, "d")),
    );
    expect_ok(
        "mixed-quote-ok",
        &law_xml("<!DOCTYPE 법령 SYSTEM \"a'b[\">", &deep(20, "d")),
    );
    let doctype = "<!DOCTYPE 법령 [<!ENTITY e '\"<z>혼합</z>\"'>]>";
    expect_ok("entity-mixed-quote", &law_xml(doctype, "&e;"));
}

#[test]
fn doc_sanitize_deep_within_limit_still_parses() {
    // cue 검증 BLK: 수리본 깊이 401(상한 안)은 원본 깊이 0이라 큰 스택 선택에서
    // 빠졌었다. 작은 스택에서도 중단 없이 통과해야 한다.
    let d = tmpdir("doc-sanitize-401");
    let xml = format!(
        "<!-- --\u{1}><lawInfo><법령명>시험법</법령명>{}</lawInfo><!-- -->",
        deep(400, "d")
    );
    let p = write_file(&d, "doc.xml", xml.as_bytes());
    assert!(klaw_xml::kdocs::parse_doc_xml(p.to_str().unwrap(), "lsAbrv").is_ok());
}


#[test]
fn long_entity_name_does_not_bypass_depth_limit() {
    // qwen 검증 validNB: 참조 이름 스캔 상한이 고정값이면 긴 이름이 절단돼
    // 확장이 깊이 계산에서 빠진다.
    let name = "e".repeat(2_000);
    let doctype = format!("<!DOCTYPE 법령 [<!ENTITY {name} \"{}\">]>", deep(30_000, "d"));
    expect_depth_err("entity-long-name", &law_xml(&doctype, &format!("&{name};")));
    let doctype = format!("<!DOCTYPE 법령 [<!ENTITY {name} \"{}\">]>", deep(200, "d"));
    expect_ok("entity-long-name-ok", &law_xml(&doctype, &format!("&{name};")));
}


#[test]
fn parameter_entity_decl_does_not_bypass_depth_limit() {
    // gemini 검증 BLK: roxmltree는 파라미터 엔티티 선언도 일반 엔티티와 같은
    // 이름공간에 적재해 본문 참조 시 확장한다. 스캐너가 % 선언을 버리면 우회된다.
    let doctype = format!("<!DOCTYPE 법령 [<!ENTITY % pe \"{}\">]>", deep(30_000, "d"));
    expect_depth_err("param-entity-deep", &law_xml(&doctype, "&pe;"));
    // 선착순 섀도잉: 먼저 선언된 % e가 뒤의 일반 e보다 이긴다.
    let doctype = format!(
        "<!DOCTYPE 법령 [<!ENTITY % e \"{}\"><!ENTITY e \"ok\">]>",
        deep(30_000, "d")
    );
    expect_depth_err("param-entity-shadow", &law_xml(&doctype, "&e;"));
    // 양성: 상한 안 % 선언 참조는 확장돼 통과한다.
    let doctype = format!("<!DOCTYPE 법령 [<!ENTITY % pe \"{}\">]>", deep(200, "d"));
    expect_ok("param-entity-shallow", &law_xml(&doctype, "&pe;"));
}
