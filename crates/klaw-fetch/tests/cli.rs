//! `klaw-fetch` 실행 경계의 재현 시험 (#767).
//!
//! 저장소 코드는 손대지 않은 상태에서, 아래 시험 중 상당수는 수정 전 코드에서 실패했다
//! (예: `--targets law,law` 는 타깃을 두 번 세었고, `--rps NaN` 은 속도 제한기에서 패닉했다).

use std::process::Command;

/// 같은 패키지의 `klaw-fetch` 실행 파일 경로. 이 환경의 cargo 는 `env!` 로는 주지 않으므로
/// 실행 시점 환경변수를 먼저 보고, 없으면 target 디렉터리에서 찾는다.
fn bin_path() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_klaw-fetch") {
        return std::path::PathBuf::from(p);
    }
    let exe = std::env::current_exe().expect("current_exe");
    let candidate = exe
        .parent()
        .and_then(|deps| deps.parent())
        .expect("target dir")
        .join("klaw-fetch");
    assert!(
        candidate.exists(),
        "klaw-fetch binary not found at {}",
        candidate.display()
    );
    candidate
}

fn run(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(bin_path())
        .args(args)
        .env_remove("KLAW_OC")
        .env_remove("LAW_OC")
        .output()
        .expect("run klaw-fetch");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("klaw_767_cli_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn rejects_nan_rps_before_sending_any_request() {
    let dir = temp_dir("nan");
    let snap = dir.to_string_lossy().into_owned();
    let (code, _, stderr) = run(&[
        "--snapshot",
        &snap,
        "--oc",
        "DUMMY",
        "--rps",
        "NaN",
        "--targets",
        "law",
    ]);
    assert_ne!(code, 0, "NaN rps must not exit 0 (stderr: {stderr})");
    assert!(
        stderr.contains("--rps must be a finite number"),
        "expected an explicit rps error, got: {stderr}"
    );
    let (code_nan, _, _) = run(&[
        "--snapshot",
        &snap,
        "--oc",
        "DUMMY",
        "--nts-rps",
        "NaN",
        "--targets",
        "law",
    ]);
    assert_ne!(code_nan, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rejects_duplicate_targets_once_and_warns() {
    let dir = temp_dir("dup");
    let snap = dir.to_string_lossy().into_owned();
    let (code, stdout, stderr) = run(&[
        "--snapshot",
        &snap,
        "--dry-run",
        "--targets",
        "law,law,prec",
    ]);
    assert_eq!(code, 0, "dry run should succeed: {stderr}");
    assert!(
        stderr.contains("duplicate target 'law'"),
        "expected a duplicate warning, got: {stderr}"
    );
    assert!(
        stdout.contains("Selected 2 targets"),
        "duplicate target must be listed once, got: {stdout}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rejects_base_url_with_query_or_plaintext_host() {
    let dir = temp_dir("base");
    let snap = dir.to_string_lossy().into_owned();
    let (code, _, stderr) = run(&[
        "--snapshot",
        &snap,
        "--oc",
        "DUMMY",
        "--targets",
        "law",
        "--base-url",
        "https://example.test/DRF?x=1",
    ]);
    assert_ne!(code, 0);
    assert!(stderr.contains("--base-url"), "stderr: {stderr}");

    let (code, _, stderr) = run(&[
        "--snapshot",
        &snap,
        "--oc",
        "DUMMY",
        "--targets",
        "law",
        "--base-url",
        "http://example.test/DRF",
    ]);
    assert_ne!(code, 0);
    assert!(
        stderr.contains("clear text") || stderr.contains("https"),
        "stderr: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rejects_missing_reuse_from_directory() {
    let dir = temp_dir("reuse");
    let snap = dir.to_string_lossy().into_owned();
    let missing = dir.join("nope").to_string_lossy().into_owned();
    let (code, _, stderr) = run(&[
        "--snapshot",
        &snap,
        "--oc",
        "DUMMY",
        "--targets",
        "law",
        "--reuse-from",
        &missing,
    ]);
    assert_ne!(code, 0);
    assert!(stderr.contains("--reuse-from"), "stderr: {stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rejects_unknown_target() {
    let dir = temp_dir("unknown");
    let snap = dir.to_string_lossy().into_owned();
    let (code, _, stderr) = run(&["--snapshot", &snap, "--targets", "noSuchTarget"]);
    assert_ne!(code, 0);
    assert!(stderr.contains("unknown target"), "stderr: {stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_preserves_incomplete_phase_in_status_json_on_nts_limit_truncation() {
    let dir = temp_dir("ntslimit_status");
    let snap_dir = dir.join("snap");
    std::fs::create_dir_all(snap_dir.join("prec/list")).unwrap();
    let staging_dir = dir.join("staging");
    std::fs::create_dir_all(staging_dir.join("prec/body")).unwrap();
    let staged_1001 = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>1001</판례정보일련번호><사건명><![CDATA[A]]></사건명><판례내용><![CDATA[스테이징 본문 텍스트입니다. 200바이트 이상을 충족하기 위해 충분한 문장을 채워 넣습니다. 0123456789012345678901234567890123456789]]></판례내용></PrecService>"#;
    std::fs::write(staging_dir.join("prec/body/1001.xml"), staged_1001).unwrap();
    // 1001 은 스테이징 재사용, 1002 는 --nts-limit 0 이 아니도록 --nts-limit 1 에 닫힌 포트 대신 2건 중 1건만 스테이징 + 2건 중 1건 절단 검증:
    // 1001(스테이징), 1002·1003(라이브 2건 -> --nts-limit 1 로 1건 절단).
    let prec_list_3 = r#"<?xml version="1.0" encoding="UTF-8"?><PrecSearch><totalCnt>3</totalCnt><prec><판례일련번호>1001</판례일련번호><사건명>A</사건명><사건번호>1</사건번호><선고일자>20250101</선고일자><데이터출처명>국세법령정보시스템</데이터출처명></prec><prec><판례일련번호>1002</판례일련번호><사건명>B</사건명><사건번호>2</사건번호><선고일자>20250102</선고일자><데이터출처명>국세법령정보시스템</데이터출처명></prec><prec><판례일련번호>1003</판례일련번호><사건명>C</사건명><사건번호>3</사건번호><선고일자>20250103</선고일자><데이터출처명>국세법령정보시스템</데이터출처명></prec></PrecSearch>"#;
    std::fs::write(snap_dir.join("prec/list/page_00001.xml"), prec_list_3).unwrap();

    let snap = snap_dir.to_string_lossy().into_owned();
    let staging = staging_dir.to_string_lossy().into_owned();
    let (code, _, stderr) = run(&[
        "--snapshot",
        &snap,
        "--oc",
        "DUMMY",
        "--targets",
        "prec",
        "--include-nts",
        "--nts-staging",
        &staging,
        "--nts-limit",
        "1",
        "--nts-action-url",
        "http://127.0.0.1:1/action.do",
        "--nts-law-prec-url",
        "http://127.0.0.1:1/precInfoP.do",
    ]);
    assert_eq!(code, 1, "incomplete run must exit 1 (stderr: {stderr})");
    let st_raw = std::fs::read_to_string(snap_dir.join("status.json")).unwrap();
    let st: serde_json::Value = serde_json::from_str(&st_raw).unwrap();
    assert_eq!(
        st["prec"]["phase"], "incomplete",
        "main must not overwrite incomplete phase with error: {st_raw}"
    );
    assert_eq!(st["prec"]["nts_truncated"], 1, "{st_raw}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn cli_exits_130_and_records_interrupted_phase_on_sigint() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://{addr}/DRF");

    let dir = temp_dir("sigint_130");
    let snap_dir = dir.join("snap");
    let snap = snap_dir.to_string_lossy().into_owned();

    let child = Command::new(bin_path())
        .args([
            "--snapshot",
            &snap,
            "--oc",
            "DUMMY",
            "--targets",
            "law",
            "--base-url",
            &base_url,
        ])
        .env_remove("KLAW_OC")
        .env_remove("LAW_OC")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn klaw-fetch");

    // 첫 목록 요청이 도착해 `run_target` 안에 진입한 뒤 SIGINT 를 보낸다.
    let (mut conn, _) = listener.accept().expect("accept page 1 request");
    let mut req_buf = [0u8; 512];
    let _ = conn.read(&mut req_buf);
    let _ = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status();
    std::thread::sleep(std::time::Duration::from_millis(120));
    // 대기 중인 요청을 닫아 진행 중 요청이 즉시 정리되게 한다.
    let _ = conn.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    drop(conn);

    let out = child.wait_with_output().expect("wait klaw-fetch");
    assert_eq!(
        out.status.code(),
        Some(130),
        "SIGINT during active target must exit 130 (stderr: {})",
        String::from_utf8_lossy(&out.stderr)
    );
    let st_raw = std::fs::read_to_string(snap_dir.join("status.json")).unwrap();
    let st: serde_json::Value = serde_json::from_str(&st_raw).unwrap();
    assert_eq!(st["law"]["phase"], "interrupted", "{st_raw}");
    assert!(!snap_dir.join("law/catalog.jsonl").exists());
    let _ = std::fs::remove_dir_all(&dir);
}
