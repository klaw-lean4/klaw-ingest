//! `klaw-xml emit-ast` 및 `verify-ast` CLI 통합 시험 (`klaw-ingest#2`, `#8`).

use klaw_spec::{AstUnit, CorpusKind, DocRole, Lifecycle};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn tmpdir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let p = std::env::temp_dir().join(format!(
        "klaw-xml-ast-cli-{tag}-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).expect("temp dir");
    p
}

fn bin() -> String {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_klaw-xml") {
        return p;
    }
    let exe = std::env::current_exe().expect("current exe");
    let mut dir = exe.parent().map(|p| p.to_path_buf());
    while let Some(d) = dir {
        let cand = d.join(if cfg!(windows) {
            "klaw-xml.exe"
        } else {
            "klaw-xml"
        });
        if cand.is_file() {
            return cand.to_string_lossy().into_owned();
        }
        dir = d.parent().map(|p| p.to_path_buf());
    }
    panic!("klaw-xml binary not found")
}

fn run(args: &[&str]) -> (i32, String, String) {
    let o = Command::new(bin()).args(args).output().expect("run klaw-xml");
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn sample_law_xml(id: &str, name: &str, eff: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <법령><기본정보><법령ID>{id}</법령ID><법령명_한글>{name}</법령명_한글><법종구분>법률</법종구분><시행일자>{eff}</시행일자></기본정보>\n\
         <조문>\n\
           <조문단위><조문번호>1</조문번호><조문여부>조문</조문여부><조문제목>목적</조문제목>\n\
             <항><항번호>①</항번호><항내용>① 이 법은 {name}의 목적을 정한다.</항내용>\n\
               <호><호번호>1.</호번호><호내용>1. 첫째 항목</호내용></호>\n\
             </항>\n\
           </조문단위>\n\
         </조문></법령>\n"
    )
}

fn write_xml(dir: &Path, name: &str, content: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, content.as_bytes()).expect("write xml");
    p
}

#[test]
fn cli_emit_and_verify_ast_v1_roundtrip_positive_and_negative() {
    let d = tmpdir("roundtrip");
    let xml1 = write_xml(
        &d,
        "253527.xml",
        &sample_law_xml("001706", "시험기본법", "20260101"),
    );
    let out = d.join("out.ast.jsonl");

    // 양성 대조: emit-ast -> verify-ast
    let (rc, stdout, stderr) = run(&[
        "emit-ast",
        "--corpus",
        "law",
        "--out",
        out.to_str().unwrap(),
        xml1.to_str().unwrap(),
    ]);
    assert_eq!(rc, 0, "emit-ast failed: {stderr}");
    assert!(
        stdout.contains("EMIT_AST_OK rows=2 input=1 ok=1 failed=0 skipped=0"),
        "{stdout}"
    );

    let (vrc, vout, verr) = run(&["verify-ast", out.to_str().unwrap()]);
    assert_eq!(vrc, 0, "verify-ast failed: {verr}");
    assert!(
        vout.contains("VERIFY_AST_OK schema=klaw.spec.v1.ast producer=klaw-xml rows=2"),
        "{vout}"
    );

    // 음성 대조 1: 손상된 XML 은 exit 1 로 거부하고 기존 out 파일을 오염시키지 않는다.
    let bad_xml = write_xml(&d, "broken.xml", "<법령><열린태그>");
    let bad_out = d.join("bad.ast.jsonl");
    let (brc, _, berr) = run(&[
        "emit-ast",
        "--out",
        bad_out.to_str().unwrap(),
        bad_xml.to_str().unwrap(),
    ]);
    assert_eq!(brc, 1, "broken xml must fail: {berr}");
    assert!(
        !bad_out.exists(),
        "failed emit-ast must not leave output file"
    );

    // 음성 대조 2: expected_rows 가 훼손된 스트림은 verify-ast 가 exit 1 로 거부한다.
    let tampered = d.join("tampered.ast.jsonl");
    let orig = std::fs::read_to_string(&out).unwrap();
    std::fs::write(
        &tampered,
        orig.replace("\"expected_rows\":2", "\"expected_rows\":99"),
    )
    .unwrap();
    let (trc, _, terr) = run(&["verify-ast", tampered.to_str().unwrap()]);
    assert_eq!(trc, 1, "tampered header must fail: {terr}");
    assert!(terr.contains("mismatch"), "{terr}");

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn issue8_cli_direct_items_kdocs_multi_sections_ctx_and_path_guards() {
    let d = tmpdir("issue8-cli");

    // 1) 직속 호 + 도입부 본문 + 부칙 만료(--as-of) + --jobs 병렬 바이트 결정성 + stdout/stdin 파이프("-")
    let law_xml = write_xml(
        &d,
        "253528.xml",
        r#"<법령>
            <기본정보>
                <법령ID>001707</법령ID>
                <법령명_한글>정의시험법</법령명_한글>
                <법종구분>대통령령</법종구분>
                <시행일자>20260101</시행일자>
                <공포일자>20251201</공포일자>
            </기본정보>
            <조문>
                <조문단위>
                    <조문번호>1</조문번호>
                    <조문여부>조문</조문여부>
                    <조문제목>정의</조문제목>
                    <조문내용>제1조(정의) 용어의 뜻은 다음 각 호와 같다.</조문내용>
                    <호><호번호>1.</호번호><호내용>1. 첫째 정의</호내용></호>
                </조문단위>
            </조문>
            <부칙>
                <부칙단위>
                    <부칙공포일자>20251201</부칙공포일자>
                    <부칙내용>부칙 제1조(유효기간) 제1조의 개정규정은 2026년 12월 31일까지 효력을 가진다.</부칙내용>
                </부칙단위>
            </부칙>
        </법령>"#,
    );

    let out_j1 = d.join("j1.ast.jsonl");
    let out_j2 = d.join("j2.ast.jsonl");
    for (jobs, dst) in [("1", &out_j1), ("2", &out_j2)] {
        let (rc, _, err) = run(&[
            "emit-ast",
            "--jobs",
            jobs,
            "--as-of",
            "2027-02-01",
            "--out",
            dst.to_str().unwrap(),
            law_xml.to_str().unwrap(),
        ]);
        assert_eq!(rc, 0, "emit-ast jobs={jobs} failed: {err}");
    }
    let b1 = std::fs::read(&out_j1).unwrap();
    let b2 = std::fs::read(&out_j2).unwrap();
    assert_eq!(b1, b2, "parallel emit-ast output must be byte-identical");

    let lines: Vec<&str> = std::str::from_utf8(&b1).unwrap().lines().collect();
    assert_eq!(lines.len(), 4, "header + lead-in article + direct item + addendum");
    let u0: AstUnit = serde_json::from_str(lines[1]).unwrap();
    let u1: AstUnit = serde_json::from_str(lines[2]).unwrap();
    assert_eq!(u0.coord.1, "제1조");
    assert_eq!(u0.coord.2, None);
    assert_eq!(u0.coord.3, None);
    assert_eq!(u0.envelope.hierarchy_level, 2);
    assert_eq!(u0.envelope.lifecycle, Lifecycle::Expired);
    assert_eq!(u1.coord.2, None);
    assert_eq!(u1.coord.3.as_deref(), Some("1"));

    // stdout("--out -") -> stdin("verify-ast -") 파이프 검증
    let (prc, pout, perr) = run(&["emit-ast", "--out", "-", law_xml.to_str().unwrap()]);
    assert_eq!(prc, 0, "emit-ast --out - failed: {perr}");
    let mut vchild = Command::new(bin())
        .args(["verify-ast", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    vchild
        .stdin
        .as_mut()
        .unwrap()
        .write_all(pout.as_bytes())
        .unwrap();
    let vres = vchild.wait_with_output().unwrap();
    assert!(
        vres.status.success(),
        "verify-ast - failed: {}",
        String::from_utf8_lossy(&vres.stderr)
    );

    // 2) 판례(--doc prec) CaseRuling norm_semantic_enabled(요지·주문=true, 이유=false) 및 신구법 다중 섹션 고유 좌표 확인
    let prec_xml = write_xml(
        &d,
        "202.xml",
        "<PrecService><판례정보일련번호>202</판례정보일련번호><사건번호>2021다1234</사건번호><선고일자>20220501</선고일자><판시사항>보증금 반환 청구</판시사항><판결요지>임대인은 보증금을 반환하여야 합니다.</판결요지><판례내용>【주 문】\n상고를 기각한다.\n【이 유】\n원심판결은 정당하다.</판례내용></PrecService>",
    );
    let prec_out = d.join("prec.ast.jsonl");
    let (rc, _, err) = run(&[
        "emit-ast",
        "--doc",
        "prec",
        "--out",
        prec_out.to_str().unwrap(),
        prec_xml.to_str().unwrap(),
    ]);
    assert_eq!(rc, 0, "prec emit-ast failed: {err}");
    let (vrc, _, verr) = run(&["verify-ast", prec_out.to_str().unwrap()]);
    assert_eq!(vrc, 0, "prec verify-ast failed: {verr}");
    let prec_str = std::fs::read_to_string(&prec_out).unwrap();
    let prec_units: Vec<AstUnit> = prec_str
        .lines()
        .skip(1)
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        prec_units.iter().map(|u| u.coord.1.as_str()).collect::<Vec<_>>(),
        vec!["판시사항", "판결요지", "주문", "이유"]
    );
    assert_eq!(prec_units[0].coord.0.corpus, CorpusKind::Precedent);
    assert_eq!(prec_units[0].envelope.doc_role, DocRole::CaseRuling);
    assert_eq!(prec_units[0].envelope.hierarchy_level, 9);
    assert!(prec_units[0].envelope.norm_semantic_enabled);
    assert!(prec_units[1].envelope.norm_semantic_enabled);
    assert!(prec_units[2].envelope.norm_semantic_enabled);
    assert!(!prec_units[3].envelope.norm_semantic_enabled);

    let oan_xml = write_xml(
        &d,
        "25.xml",
        "<OldAndNewService><신조문_기본정보><법령ID>25</법령ID><법령명>시험법</법령명><법종구분>법률</법종구분><시행일자>20240101</시행일자></신조문_기본정보><구조문목록><조문>제1조 구1</조문><조문>제2조 구2</조문></구조문목록><신조문목록><조문>제1조 신1</조문></신조문목록></OldAndNewService>",
    );
    let oan_out = d.join("oan.ast.jsonl");
    let (rc, _, err) = run(&[
        "emit-ast",
        "--doc",
        "oldAndNew",
        "--out",
        oan_out.to_str().unwrap(),
        oan_xml.to_str().unwrap(),
    ]);
    assert_eq!(rc, 0, "oldAndNew emit-ast failed: {err}");
    let oan_text = std::fs::read_to_string(&oan_out).unwrap();
    let oan_units: Vec<AstUnit> = oan_text
        .lines()
        .skip(1)
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(oan_units.len(), 3);
    assert_ne!(
        oan_units[0].coord, oan_units[1].coord,
        "다중 구조문 섹션 좌표가 서로 충돌하면 안 됨"
    );

    // 3) 음성 대조: --out 과 입력 XML 동일 경로 충돌은 exit 2 로 거부하고 원본 XML 을 지킨다.
    let (same_rc, _, _) = run(&[
        "emit-ast",
        "--out",
        law_xml.to_str().unwrap(),
        law_xml.to_str().unwrap(),
    ]);
    assert_eq!(same_rc, 2);
    assert!(std::fs::read_to_string(&law_xml)
        .unwrap()
        .contains("정의시험법"));

    // 4) 음성 대조: 빈 줄이 섞인 스트림은 verify-ast 가 exit 1 로 거부한다.
    let mut with_blank = String::new();
    with_blank.push_str(lines[0]);
    with_blank.push_str("\n\n");
    with_blank.push_str(lines[1]);
    with_blank.push('\n');
    let blank_p = d.join("blank.ast.jsonl");
    std::fs::write(&blank_p, with_blank).unwrap();
    let (brc, _, _) = run(&["verify-ast", blank_p.to_str().unwrap()]);
    assert_eq!(brc, 1);

    // 5) 음성 대조: --out 이 --list 파일 자체면 exit 2 로 거부한다.
    let list_p = d.join("inputs.txt");
    std::fs::write(&list_p, format!("{}\n", law_xml.display())).unwrap();
    let (lrc, _, _) = run(&[
        "emit-ast",
        "--list",
        list_p.to_str().unwrap(),
        "--out",
        list_p.to_str().unwrap(),
    ]);
    assert_eq!(lrc, 2);
    assert!(std::fs::read_to_string(&list_p)
        .unwrap()
        .contains("253528.xml"));

    let _ = std::fs::remove_dir_all(&d);
}
