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
        .join(format!("klaw-fetch{}", std::env::consts::EXE_SUFFIX));
    assert!(
        candidate.exists(),
        "klaw-fetch binary not found at {}",
        candidate.display()
    );
    candidate
}

fn nts_bin_path() -> std::path::PathBuf {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_klaw-fetch-nts") {
        return std::path::PathBuf::from(p);
    }
    let exe = std::env::current_exe().expect("current_exe");
    let candidate = exe
        .parent()
        .and_then(|deps| deps.parent())
        .expect("target dir")
        .join(format!("klaw-fetch-nts{}", std::env::consts::EXE_SUFFIX));
    assert!(
        candidate.exists(),
        "klaw-fetch-nts binary not found at {}",
        candidate.display()
    );
    candidate
}

fn run_nts(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(nts_bin_path())
        .args(args)
        .output()
        .expect("run klaw-fetch-nts");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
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

/// 로컬 루프백 HTTP 서버로 `klaw-fetch-nts` 자식 프로세스의 실제 종료 코드를 검증한다 (#14).
/// 요청 본문(`Content-Length`)까지 모두 읽고 응답해야 커널 TCP RST 경합이 생기지 않는다.
fn spawn_mock_nts_server() -> (
    String,
    String,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::thread::JoinHandle<()>,
) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock nts server");
    let addr = listener.local_addr().expect("local_addr");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();

    let handle = std::thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut buf = Vec::with_capacity(2048);
            let mut chunk = [0u8; 1024];
            let mut header_end = None;
            while header_end.is_none() {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
                    }
                }
            }
            let Some(hend) = header_end else {
                continue;
            };
            let head_str = String::from_utf8_lossy(&buf[..hend]).into_owned();
            let content_len = head_str
                .lines()
                .find_map(|ln| {
                    let (k, v) = ln.split_once(':')?;
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        v.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            while buf.len() < hend + content_len {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                }
            }
            let first_line = head_str.lines().next().unwrap_or("");
            let body_str = String::from_utf8_lossy(&buf[hend..]).into_owned();

            let (ctype, resp_body) = if first_line.starts_with("GET /precInfoP.do") {
                if first_line.contains("precSeq=101") {
                    ("text/html; charset=UTF-8", "<html><body>ntstDcmId=9101</body></html>".to_string())
                } else if first_line.contains("precSeq=102") {
                    ("text/html; charset=UTF-8", "<html><body>ntstDcmId=9102</body></html>".to_string())
                } else if first_line.contains("precSeq=103") {
                    ("text/html; charset=UTF-8", "<html><body>ntstDcmId=9103</body></html>".to_string())
                } else if first_line.contains("precSeq=104") {
                    ("text/html; charset=UTF-8", "<html><body>ntstDcmId=9104</body></html>".to_string())
                } else if first_line.contains("precSeq=105") {
                    ("text/html; charset=UTF-8", "<html><body>ntstDcmId=9105</body></html>".to_string())
                } else {
                    // NO_DCM_ID (정상 HTML 이지만 ntstDcmId 링크가 없는 경우)
                    ("text/html; charset=UTF-8", "<html><body>no nts document link</body></html>".to_string())
                }
            } else {
                // POST /action.do: URL 인코딩된 paramData 에서 ntstDcmId 숫자열을 찾는다.
                let decoded = body_str
                    .replace("%22", "\"")
                    .replace("%3A", ":")
                    .replace("%2C", ",")
                    .replace("%7B", "{")
                    .replace("%7D", "}")
                    .replace('+', " ");
                let json_payload = if decoded.contains("\"ntstDcmId\":\"9101\"")
                    || decoded.contains("\"ntstDcmId\": \"9101\"")
                {
                    serde_json::json!({
                        "status": "SUCCESS",
                        "data": {
                            "ASIQTB002PR01": {
                                "dcmDVO": {
                                    "ntstDcmId": "9101",
                                    "ntstDcmTtl": "정상 판례 101",
                                    "ntstDcmDscmCntn": "대법원-2026두101",
                                    "ntstDcmClCd": "09",
                                    "ntstDcmRgtDt": "20260101",
                                    "ntstDcmGistCntn": "판결 요지"
                                },
                                "dcmHwpEditorDVOList": [
                                    {"dcmFleTy": "html", "dcmFleByte": "<p>판례 본문 텍스트입니다.</p>"}
                                ]
                            }
                        }
                    })
                } else if decoded.contains("\"ntstDcmId\":\"9105\"")
                    || decoded.contains("\"ntstDcmId\": \"9105\"")
                {
                    serde_json::json!({
                        "status": "SUCCESS",
                        "data": {
                            "ASIQTB002PR01": {
                                "dcmDVO": {
                                    "ntstDcmId": "9105",
                                    "ntstDcmTtl": "정상 판례 105",
                                    "ntstDcmDscmCntn": "대법원-2026두105",
                                    "ntstDcmClCd": "09",
                                    "ntstDcmRgtDt": "20260102",
                                    "ntstDcmGistCntn": "판결 요지 2"
                                },
                                "dcmHwpEditorDVOList": [
                                    {"dcmFleTy": "html", "dcmFleByte": "<p>두 번째 판례 본문입니다.</p>"}
                                ]
                            }
                        }
                    })
                } else if decoded.contains("\"ntstDcmId\":\"9103\"")
                    || decoded.contains("\"ntstDcmId\": \"9103\"")
                {
                    // EMPTY_CONTENT (SUCCESS 이지만 본문 비어 있음)
                    serde_json::json!({
                        "status": "SUCCESS",
                        "data": {
                            "ASIQTB002PR01": {
                                "dcmDVO": {
                                    "ntstDcmId": "9103",
                                    "ntstDcmTtl": "빈 본문 문서"
                                },
                                "dcmHwpEditorDVOList": []
                            }
                        }
                    })
                } else if decoded.contains("\"ntstDcmId\":\"9104\"")
                    || decoded.contains("\"ntstDcmId\": \"9104\"")
                {
                    // IDENTITY_MISMATCH (요청 ID 와 응답 ntstDcmId 불일치)
                    serde_json::json!({
                        "status": "SUCCESS",
                        "data": {
                            "ASIQTB002PR01": {
                                "dcmDVO": {
                                    "ntstDcmId": "9999",
                                    "ntstDcmTtl": "신원 불일치 문서",
                                    "ntstDcmRplyCntn": "다른 문서 본문"
                                },
                                "dcmHwpEditorDVOList": [
                                    {"dcmFleTy": "html", "dcmFleByte": "<p>다른 문서</p>"}
                                ]
                            }
                        }
                    })
                } else if decoded.contains("\"ntstDcmId\":\"010000000000053861\"")
                    || decoded.contains("\"ntstDcmId\": \"010000000000053861\"")
                {
                    serde_json::json!({
                        "status": "SUCCESS",
                        "data": {
                            "ASIQTB002PR01": {
                                "dcmDVO": {
                                    "ntstDcmId": "010000000000053861",
                                    "ntstDcmTtl": "정상 법령해석",
                                    "ntstDcmRplyCntn": "법령해석 회신 본문"
                                }
                            }
                        }
                    })
                } else if decoded.contains("\"ntstDcmId\":\"010000000000053862\"")
                    || decoded.contains("\"ntstDcmId\": \"010000000000053862\"")
                {
                    serde_json::json!({
                        "status": "SUCCESS",
                        "data": {
                            "ASIQTB002PR01": {
                                "dcmDVO": {
                                    "ntstDcmId": "010000000000053862",
                                    "ntstDcmTtl": "정상 법령해석 2",
                                    "ntstDcmRplyCntn": "법령해석 회신 본문 2"
                                }
                            }
                        }
                    })
                } else {
                    // API_FAIL (예: 9102 또는 cgm 9202)
                    serde_json::json!({
                        "status": "FAIL",
                        "message": "upstream failure"
                    })
                };
                ("application/json; charset=UTF-8", json_payload.to_string())
            };

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                resp_body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    (
        format!("http://{addr}/action.do"),
        format!("http://{addr}/precInfoP.do"),
        stop,
        handle,
    )
}

#[test]
fn nts_cli_scrape_and_scrape_cgm_exit_nonzero_on_non_ok_and_zero_on_ok() {
    let (action_url, prec_url, stop, handle) = spawn_mock_nts_server();

    // 1. 음성 대조(INV-10, `scrape`): 비-OK 상태(`API_FAIL`, `EMPTY_CONTENT`,
    //    `IDENTITY_MISMATCH`, `NO_DCM_ID`) 단건 및 혼합 수집은 실제 프로세스가 exit 1 로 종료한다.
    for (serial, expected_status) in [
        ("102", "API_FAIL"),
        ("103", "EMPTY_CONTENT"),
        ("104", "IDENTITY_MISMATCH"),
        ("199", "NO_DCM_ID"),
    ] {
        let (code, stdout, stderr) = run_nts(&[
            "--nts-action-url",
            &action_url,
            "--nts-law-prec-url",
            &prec_url,
            "scrape",
            "--rps",
            "1000",
            serial,
        ]);
        assert_eq!(
            code, 1,
            "scrape {serial} ({expected_status}) must exit 1 (stdout: {stdout}, stderr: {stderr})"
        );
        assert!(
            stdout.contains(&format!("== serial {serial} {expected_status}")),
            "stdout missing status {expected_status}: {stdout}"
        );
        assert!(
            stdout.contains("DONE ok=0 failed=1"),
            "stdout missing DONE ok=0 failed=1: {stdout}"
        );
        assert!(
            stderr.contains(&format!("ERROR status={expected_status}")),
            "stderr missing ERROR status={expected_status}: {stderr}"
        );
    }

    // `scrape` 혼합(OK 1건 + API_FAIL 1건) => DONE ok=1 failed=1, exit 1.
    let (code_mix, stdout_mix, stderr_mix) = run_nts(&[
        "--nts-action-url",
        &action_url,
        "--nts-law-prec-url",
        &prec_url,
        "scrape",
        "--rps",
        "1000",
        "101",
        "102",
    ]);
    assert_eq!(code_mix, 1, "mixed scrape must exit 1 (stderr: {stderr_mix})");
    assert!(stdout_mix.contains("DONE ok=1 failed=1"), "stdout: {stdout_mix}");

    // 2. 양성 대조(INV-10, `scrape`): 전건 `OK` 이면 실제 프로세스가 exit 0 으로 종료한다.
    let (code_ok, stdout_ok, stderr_ok) = run_nts(&[
        "--nts-action-url",
        &action_url,
        "--nts-law-prec-url",
        &prec_url,
        "scrape",
        "--rps",
        "1000",
        "101",
        "105",
    ]);
    assert_eq!(code_ok, 0, "all-OK scrape must exit 0 (stderr: {stderr_ok})");
    assert!(stdout_ok.contains("DONE ok=2 failed=0"), "stdout: {stdout_ok}");
    assert!(stderr_ok.is_empty(), "unexpected stderr on all-OK scrape: {stderr_ok}");

    // 3. 음성 대조(INV-10, `scrape-cgm`): 비-OK 상태(`API_FAIL`, `EMPTY_CONTENT`,
    //    `IDENTITY_MISMATCH`) 단건 및 혼합 수집도 실제 프로세스가 exit 1 로 종료한다.
    for (dcm_id, expected_status) in [
        ("9202", "API_FAIL"),
        ("9103", "EMPTY_CONTENT"),
        ("9104", "IDENTITY_MISMATCH"),
    ] {
        let (code, stdout, stderr) = run_nts(&[
            "--nts-action-url",
            &action_url,
            "--nts-law-prec-url",
            &prec_url,
            "scrape-cgm",
            "--rps",
            "1000",
            dcm_id,
        ]);
        assert_eq!(
            code, 1,
            "scrape-cgm {dcm_id} ({expected_status}) must exit 1 (stdout: {stdout}, stderr: {stderr})"
        );
        assert!(
            stdout.contains("DONE ok=0 failed=1"),
            "stdout missing DONE ok=0 failed=1: {stdout}"
        );
        assert!(
            stderr.contains(&format!("ERROR status={expected_status}")),
            "stderr missing ERROR status={expected_status}: {stderr}"
        );
    }

    let (code_cgm_mix, stdout_cgm_mix, _) = run_nts(&[
        "--nts-action-url",
        &action_url,
        "--nts-law-prec-url",
        &prec_url,
        "scrape-cgm",
        "--rps",
        "1000",
        "010000000000053861",
        "9202",
    ]);
    assert_eq!(code_cgm_mix, 1, "mixed scrape-cgm must exit 1");
    assert!(
        stdout_cgm_mix.contains("DONE ok=1 failed=1"),
        "stdout: {stdout_cgm_mix}"
    );

    // 4. 양성 대조(INV-10, `scrape-cgm`): 전건 `OK` 이면 실제 프로세스가 exit 0 으로 종료한다.
    let (code_cgm_ok, stdout_cgm_ok, stderr_cgm_ok) = run_nts(&[
        "--nts-action-url",
        &action_url,
        "--nts-law-prec-url",
        &prec_url,
        "scrape-cgm",
        "--rps",
        "1000",
        "010000000000053861",
        "010000000000053862",
    ]);
    assert_eq!(
        code_cgm_ok, 0,
        "all-OK scrape-cgm must exit 0 (stderr: {stderr_cgm_ok})"
    );
    assert!(
        stdout_cgm_ok.contains("DONE ok=2 failed=0"),
        "stdout: {stdout_cgm_ok}"
    );
    assert!(
        stderr_cgm_ok.is_empty(),
        "unexpected stderr on all-OK scrape-cgm: {stderr_cgm_ok}"
    );

    // 5. 엔드포인트 URL 경계 거부(음성 대조): 외부 평문 http 와 쿼리 포함 URL 은 요청 전에 거부된다.
    let (bad_http_code, _, bad_http_err) = run_nts(&[
        "--nts-action-url",
        "http://example.test/action.do",
        "scrape",
        "101",
    ]);
    assert_ne!(bad_http_code, 0);
    assert!(bad_http_err.contains("loopback"), "stderr: {bad_http_err}");

    let (bad_query_code, _, bad_query_err) = run_nts(&[
        "--nts-law-prec-url",
        "https://www.law.go.kr/LSW/precInfoP.do?x=1",
        "scrape",
        "101",
    ]);
    assert_ne!(bad_query_code, 0);
    assert!(bad_query_err.contains("query"), "stderr: {bad_query_err}");

    for spoof_host in [
        "http://localhost.evil.test/action.do",
        "http://evil-localhost/action.do",
    ] {
        let (spoof_code, _, spoof_err) =
            run_nts(&["--nts-action-url", spoof_host, "scrape", "101"]);
        assert_ne!(spoof_code, 0, "{spoof_host} must be rejected");
        assert!(spoof_err.contains("loopback"), "stderr: {spoof_err}");
    }

    let (pw_only_code, _, pw_only_err) = run_nts(&[
        "--nts-action-url",
        "https://:cli_pw_only_canary@taxlaw.nts.go.kr/action.do",
        "scrape",
        "101",
    ]);
    assert_ne!(pw_only_code, 0);
    assert!(
        pw_only_err.contains("credentials") && !pw_only_err.contains("cli_pw_only_canary"),
        "stderr: {pw_only_err}"
    );

    let (malformed_cred_code, mal_out, malformed_cred_err) = run_nts(&[
        "--nts-action-url",
        "https://user:cli_parse_fail_canary@host:99999/action.do",
        "scrape",
        "101",
    ]);
    assert_ne!(malformed_cred_code, 0);
    assert!(
        !malformed_cred_err.contains("cli_parse_fail_canary")
            && !malformed_cred_err.contains("user:")
            && !mal_out.contains("cli_parse_fail_canary"),
        "credential leaked on parse error: stderr={malformed_cred_err} stdout={mal_out}"
    );

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = std::net::TcpStream::connect(
        action_url
            .trim_start_matches("http://")
            .trim_end_matches("/action.do"),
    );
    let _ = handle.join();
}


#[test]
fn nts_cli_batch_and_batch_cgm_refetch_staging_xml_with_mismatched_serial() {
    let (action_url, prec_url, stop, handle) = spawn_mock_nts_server();
    let dir = temp_dir("batch_staging_identity");

    // batch (prec): 다른 사건의 판례정보일련번호를 담은 스테이징 XML 은 완료로 세지 않는다.
    let prec_dir = dir.join("prec");
    let prec_staging = prec_dir.join("staging");
    std::fs::create_dir_all(&prec_staging).unwrap();
    let prec_catalog = prec_dir.join("catalog.jsonl");
    std::fs::write(
        &prec_catalog,
        "{\"serial\":\"101\",\"name\":\"A\",\"kind\":\"1\",\"eff\":\"20260101\",\"source\":\"국세법령정보시스템\"}\n{\"serial\":\"105\",\"name\":\"B\",\"kind\":\"2\",\"eff\":\"20260101\",\"source\":\"국세법령정보시스템\"}\n",
    )
    .unwrap();
    let wrong_prec = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>999</판례정보일련번호><사건명><![CDATA[다른 사건]]></사건명><판례내용><![CDATA[다른 사건의 본문 텍스트입니다. 200바이트 이상을 채우기 위한 문장 012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789]]></판례내용></PrecService>"#;
    std::fs::write(prec_staging.join("101.xml"), wrong_prec).unwrap();
    let good_prec = r#"<?xml version="1.0" encoding="UTF-8"?><PrecService><판례정보일련번호>105</판례정보일련번호><사건명><![CDATA[맞는 사건]]></사건명><판례내용><![CDATA[맞는 사건의 본문 텍스트입니다. 200바이트 이상을 채우기 위한 문장 012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789]]></판례내용></PrecService>"#;
    std::fs::write(prec_staging.join("105.xml"), good_prec).unwrap();

    let (code, stdout, stderr) = run_nts(&[
        "--nts-action-url",
        &action_url,
        "--nts-law-prec-url",
        &prec_url,
        "batch",
        "--catalog",
        prec_catalog.to_str().unwrap(),
        "--staging",
        prec_staging.to_str().unwrap(),
        "--rps",
        "1000",
        "--workers",
        "2",
    ]);
    assert_eq!(code, 0, "batch must exit 0 (stdout: {stdout}, stderr: {stderr})");
    assert!(
        stdout.contains("todo=1"),
        "only the wrong-identity staging file must be fetched: {stdout}"
    );
    assert!(stdout.contains("DONE ok=1 fail=0"), "stdout: {stdout}");
    let refetched = std::fs::read_to_string(prec_staging.join("101.xml")).unwrap();
    assert!(
        refetched.contains("<판례정보일련번호>101</판례정보일련번호>"),
        "re-fetched body must replace wrong-identity XML: {refetched}"
    );
    let untouched = std::fs::read_to_string(prec_staging.join("105.xml")).unwrap();
    assert_eq!(untouched, good_prec, "matching staging XML must be reused as-is");

    // batch-cgm: 법령해석일련번호가 다른 스테이징 XML 도 다시 받는다.
    let cgm_dir = dir.join("cgm");
    let cgm_staging = cgm_dir.join("staging");
    std::fs::create_dir_all(&cgm_staging).unwrap();
    let cgm_catalog = cgm_dir.join("catalog.jsonl");
    std::fs::write(
        &cgm_catalog,
        "{\"serial\":\"620001\",\"name\":\"해석A\",\"kind\":\"1\",\"eff\":\"20260101\",\"detail_link\":\"https://taxlaw.nts.go.kr/qt/USEQTA002P.do?ntstDcmId=010000000000053861\"}\n{\"serial\":\"620002\",\"name\":\"해석B\",\"kind\":\"2\",\"eff\":\"20260101\",\"detail_link\":\"https://taxlaw.nts.go.kr/qt/USEQTA002P.do?ntstDcmId=010000000000053862\"}\n",
    )
    .unwrap();
    let wrong_cgm = r#"<?xml version="1.0" encoding="UTF-8"?><CgmExpcService><법령해석일련번호>999</법령해석일련번호><안건명><![CDATA[다른 해석]]></안건명><회답><![CDATA[다른 해석의 본문 텍스트입니다. 200바이트 이상을 채우기 위한 문장 012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789]]></회답></CgmExpcService>"#;
    std::fs::write(cgm_staging.join("620001.xml"), wrong_cgm).unwrap();
    let good_cgm = r#"<?xml version="1.0" encoding="UTF-8"?><CgmExpcService><법령해석일련번호>620002</법령해석일련번호><안건명><![CDATA[맞는 해석]]></안건명><회답><![CDATA[맞는 해석의 본문 텍스트입니다. 200바이트 이상을 채우기 위한 문장 012345678901234567890123456789012345678901234567890123456789012345678901234567890123456789]]></회답></CgmExpcService>"#;
    std::fs::write(cgm_staging.join("620002.xml"), good_cgm).unwrap();

    let (code_cgm, stdout_cgm, stderr_cgm) = run_nts(&[
        "--nts-action-url",
        &action_url,
        "--nts-law-prec-url",
        &prec_url,
        "batch-cgm",
        "--catalog",
        cgm_catalog.to_str().unwrap(),
        "--staging",
        cgm_staging.to_str().unwrap(),
        "--rps",
        "1000",
        "--workers",
        "2",
    ]);
    assert_eq!(
        code_cgm, 0,
        "batch-cgm must exit 0 (stdout: {stdout_cgm}, stderr: {stderr_cgm})"
    );
    assert!(
        stdout_cgm.contains("todo=1"),
        "only the wrong-identity staging file must be fetched: {stdout_cgm}"
    );
    assert!(stdout_cgm.contains("DONE ok=1 fail=0"), "stdout: {stdout_cgm}");
    let refetched_cgm = std::fs::read_to_string(cgm_staging.join("620001.xml")).unwrap();
    assert!(
        refetched_cgm.contains("<법령해석일련번호>620001</법령해석일련번호>"),
        "re-fetched body must replace wrong-identity XML: {refetched_cgm}"
    );
    let untouched_cgm = std::fs::read_to_string(cgm_staging.join("620002.xml")).unwrap();
    assert_eq!(untouched_cgm, good_cgm, "matching staging XML must be reused as-is");

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = std::net::TcpStream::connect(
        action_url
            .trim_start_matches("http://")
            .trim_end_matches("/action.do"),
    );
    let _ = handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn klaw_fetch_cli_enforces_nts_endpoint_url_symmetry_61() {
    let dir = temp_dir("nts_url_sym_61");
    let snap = dir.to_string_lossy().into_owned();
    for ok_url in [
        "https://taxlaw.nts.go.kr/action.do",
        "http://127.0.0.1:18080/action.do",
        "http://[::1]:18080/precInfoP.do",
        "http://localhost:18080/action.do",
    ] {
        for flag in ["--nts-action-url", "--nts-law-prec-url"] {
            let (code, stdout, stderr) = run(&["--snapshot", &snap, "--dry-run", "--targets", "law", flag, ok_url]);
            assert_eq!(code, 0, "{stderr}");
            assert!(stdout.contains("Selected 1 targets"), "{stdout}");
        }
    }
    let pw = format!("https://:cli_pw_only_canary@taxlaw.nts.go.kr/action.do");
    let mal = format!("https://user:cli_parse_fail_canary@host:99999/action.do");
    for (bad_url, exp) in [
        ("http://example.test/action.do", "loopback"),
        ("http://localhost.evil.test/action.do", "loopback"),
        ("http://evil-localhost/action.do", "loopback"),
        ("http://203.0.113.1/action.do", "loopback"),
        ("http://0.0.0.0/action.do", "loopback"),
        ("http://[2001:db8::1]/action.do", "loopback"),
        ("http://[::ffff:127.0.0.1]/action.do", "loopback"),
        ("https://www.law.go.kr/LSW/precInfoP.do?x=1", "query"),
        ("https://www.law.go.kr/LSW/precInfoP.do#frag", "fragment"),
        (pw.as_str(), "credentials"),
        (mal.as_str(), "raw input omitted"),
    ] {
        for flag in ["--nts-action-url", "--nts-law-prec-url"] {
            for extra in [&["--dry-run"][..], &["--oc", "DUMMY"][..]] {
                let mut args = vec!["--snapshot", &snap, "--targets", "law", flag, bad_url];
                args.extend_from_slice(extra);
                let (code, stdout, stderr) = run(&args);
                assert_ne!(code, 0, "{flag}={bad_url}");
                assert!(stderr.contains(flag) && stderr.contains(exp), "{stderr}");
                for c in ["cli_pw_only_canary", "cli_parse_fail_canary", "user:"] {
                    assert!(!stderr.contains(c) && !stdout.contains(c), "leaked {c}");
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn warns_missing_include_nts_per_mode_on_stderr() {
    let dir = temp_dir("nts_warn_modes");
    let snap = dir.to_string_lossy().into_owned();

    // 양성 1: prec 단독은 skipped_source / incomplete 경고를 stderr 에 출력한다.
    let (code, _, stderr_prec) = run(&["--snapshot", &snap, "--dry-run", "--targets", "prec"]);
    assert_eq!(code, 0, "{stderr_prec}");
    assert!(
        stderr_prec.contains("WARN: --include-nts is off;")
            && stderr_prec.contains("bodies for prec will be skipped (skipped_source)")
            && stderr_prec.contains("end incomplete")
            && !stderr_prec.contains("done_list_only"),
        "{stderr_prec}"
    );

    // 양성 2: CgmExpcBody 타깃(moefCgmExpc, ntsCgmExpc)은 본문 미수집 + done_list_only 경고를
    // 출력하며, skipped_source 건너뜀이나 incomplete 종료를 주장하지 않는다.
    let (code, _, stderr_cgm) = run(&[
        "--snapshot",
        &snap,
        "--dry-run",
        "--targets",
        "moefCgmExpc,ntsCgmExpc",
    ]);
    assert_eq!(code, 0, "{stderr_cgm}");
    assert!(
        stderr_cgm.contains("WARN: --include-nts is off;")
            && stderr_cgm.contains("NTS bodies for moefCgmExpc,ntsCgmExpc will not be collected")
            && stderr_cgm.contains("done_list_only, no skipped_source")
            && !stderr_cgm.contains("will be skipped (skipped_source)")
            && !stderr_cgm.contains("end incomplete"),
        "{stderr_cgm}"
    );

    // 양성 3: 혼합 선택은 두 모드 절을 모두 정확히 출력한다.
    let (code, _, stderr_both) = run(&[
        "--snapshot",
        &snap,
        "--dry-run",
        "--targets",
        "prec,ntsCgmExpc",
    ]);
    assert_eq!(code, 0, "{stderr_both}");
    assert!(
        stderr_both.contains("bodies for prec will be skipped (skipped_source) and those targets will end incomplete; NTS bodies for ntsCgmExpc will not be collected and those targets will finish list-only (done_list_only, no skipped_source)"),
        "{stderr_both}"
    );

    // 음성 대조 3종: 비-NTS 타깃, --include-nts, --list-only 는 모두 경고를 출력하지 않는다.
    for args in [
        &[
            "--snapshot",
            snap.as_str(),
            "--dry-run",
            "--targets",
            "law,expc",
        ][..],
        &[
            "--snapshot",
            snap.as_str(),
            "--dry-run",
            "--targets",
            "prec,moefCgmExpc,ntsCgmExpc",
            "--include-nts",
        ][..],
        &[
            "--snapshot",
            snap.as_str(),
            "--dry-run",
            "--targets",
            "prec,moefCgmExpc,ntsCgmExpc",
            "--list-only",
        ][..],
    ] {
        let (code, _, stderr_neg) = run(args);
        assert_eq!(code, 0, "{stderr_neg}");
        assert!(
            !stderr_neg.contains("WARN: --include-nts is off"),
            "unexpected warning for {args:?}: {stderr_neg}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}
