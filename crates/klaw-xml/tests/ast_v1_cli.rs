//! `klaw-xml emit-ast` 및 `verify-ast` CLI 통합 시험 (`klaw-ingest#2`).

use std::path::{Path, PathBuf};
use std::process::Command;

fn tmpdir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("klaw-xml-ast-cli-{}-{}", tag, std::process::id()));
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
    let xml1 = write_xml(&d, "253527.xml", &sample_law_xml("001706", "시험기본법", "20260101"));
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
    assert!(stdout.contains("EMIT_AST_OK rows=2 input=1 ok=1 failed=0 skipped=0"), "{stdout}");

    let (vrc, vout, verr) = run(&["verify-ast", out.to_str().unwrap()]);
    assert_eq!(vrc, 0, "verify-ast failed: {verr}");
    assert!(vout.contains("VERIFY_AST_OK schema=klaw.spec.v1.ast producer=klaw-xml rows=2"), "{vout}");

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
    assert!(!bad_out.exists(), "failed emit-ast must not leave output file");

    // 음성 대조 2: expected_rows 가 훼손된 스트림은 verify-ast 가 exit 1 로 거부한다.
    let tampered = d.join("tampered.ast.jsonl");
    let orig = std::fs::read_to_string(&out).unwrap();
    std::fs::write(&tampered, orig.replace("\"expected_rows\":2", "\"expected_rows\":99")).unwrap();
    let (trc, _, terr) = run(&["verify-ast", tampered.to_str().unwrap()]);
    assert_eq!(trc, 1, "tampered header must fail: {terr}");
    assert!(terr.contains("mismatch"), "{terr}");

    let _ = std::fs::remove_dir_all(&d);
}
