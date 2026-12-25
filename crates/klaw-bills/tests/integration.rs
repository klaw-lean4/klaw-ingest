use klaw_bills::auth::{AssemblyApiKey, AuthError};
use klaw_bills::client::{
    parse_open_assembly_response, BillQuery, BillSource, ClientError, OpenAssemblyClient,
};
use klaw_bills::crosscheck::{
    cross_check_against_table, unit_coord_key, ComparisonRow, CrossCheckStatus,
};
use klaw_bills::patcher::{
    build_all_legislative_patches, build_cross_statute_patches, build_legislative_patch,
    classify_bill, parse_addendum_cross_statute_amendments, parse_partial_amend_ops,
    parse_unit_coord, read_bill_patch_jsonl, write_bill_patch_jsonl, AmendmentKind,
    BILL_PATCH_PRODUCER, BILL_PATCH_SCHEMA_ID,
};
use klaw_spec::bill_patch::{LegislativePatch, PartialAmendOp};
use klaw_spec::{CalendarDate, Conservation, CorpusKind, DocUid, UnitCoord};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("assembly")
        .join(name)
}

/// 같은 패키지의 `klaw-bills` 실행 파일 경로. 일부 cargo 환경은 `CARGO_BIN_EXE_klaw-bills`를
/// 컴파일 시점 `env!`로 주지 않으므로(단독 `--test` 빌드 등), 실행 시점 환경변수를 먼저
/// 보고 없으면 target 프로필 디렉터리에서만 찾는다 (`klaw-fetch` 시험과 동일 패턴).
fn bin_path() -> PathBuf {
    if let Ok(p) = std::env::var("CARGO_BIN_EXE_klaw-bills") {
        return PathBuf::from(p);
    }
    // 시험 바이너리 위치는 cargo 버전에 따라 target/debug/build/<pkg>/<hash>/out/ 또는
    // target/debug/deps/ 로 달라지므로, 거기서 프로필 디렉터리(target/debug)를 도출해
    // 그 디렉터리의 실행 파일만 찾는다. 조상 디렉터리로는 올라가지 않는다.
    let exe = std::env::current_exe().expect("current_exe");
    let file = format!("klaw-bills{}", std::env::consts::EXE_SUFFIX);
    find_bin_in_profile_dir(&exe, &file).unwrap_or_else(|| {
        panic!(
            "klaw-bills binary not found in profile dir of {}",
            exe.display()
        )
    })
}

/// 시험 바이너리 경로(`<profile>/deps/<test>` 또는 `<profile>/build/<pkg>/<hash>/out/<test>`)에서
/// 프로필 디렉터리(`<profile>`)를 도출하고 그 디렉터리의 실행 파일만 후보로 삼는다.
/// 상위(조상) 디렉터리는 보지 않으므로, 실제 바이너리가 없을 때 조상의 동명 decoy 파일을
/// 실행하는 일이 없다.
fn find_bin_in_profile_dir(exe: &Path, file: &str) -> Option<PathBuf> {
    let profile_dir = exe
        .ancestors()
        .skip(1)
        .find(|anc| {
            matches!(
                anc.file_name().and_then(|n| n.to_str()),
                Some("deps" | "build")
            )
        })
        .and_then(|anc| anc.parent())?;
    let candidate = profile_dir.join(file);
    candidate.is_file().then_some(candidate)
}

fn sample_doc() -> DocUid {
    DocUid {
        corpus: CorpusKind::Law,
        raw_id: "011357".to_string(),
        mst: "253527".to_string(),
        eff_date: CalendarDate::new(2026, 1, 1).unwrap(),
    }
}

#[test]
fn auth_key_redacts_in_debug_display_and_errors() {
    let secret = "TEST_SYNTHETIC_SECRET_VALUE_987654";
    let key = AssemblyApiKey::from_raw(format!("  {secret}\r\n")).unwrap();

    assert_eq!(format!("{key:?}"), "AssemblyApiKey([REDACTED])");
    assert_eq!(format!("{key}"), "AssemblyApiKey([REDACTED])");
    assert!(!format!("{key:?}").contains(secret));
    assert!(!format!("{key}").contains(secret));

    let redacted = key.redact_text(&format!(
        "request failed for https://open.assembly.go.kr?KEY={secret}&AGE=22"
    ));
    assert!(!redacted.contains(secret));
    assert!(redacted.contains("KEY=[REDACTED]"));

    // Empty key must be rejected
    assert!(matches!(
        AssemblyApiKey::from_raw("  \r\n\t "),
        Err(AuthError::EmptyKey)
    ));

    // Precedence: env_key > key_file > env_key_file
    let tmp = std::env::temp_dir().join("klaw_bills_test_key_file.txt");
    std::fs::write(&tmp, "FILE_SYNTHETIC_KEY\r\n").unwrap();

    let from_env = AssemblyApiKey::load_with_env(Some(&tmp), Some(secret), None).unwrap();
    assert_eq!(from_env, key);

    let from_file = AssemblyApiKey::load_with_env(Some(&tmp), None, None).unwrap();
    assert_eq!(
        from_file,
        AssemblyApiKey::from_raw("FILE_SYNTHETIC_KEY").unwrap()
    );

    let from_env_file =
        AssemblyApiKey::load_with_env(None, None, Some(tmp.to_str().unwrap())).unwrap();
    assert_eq!(from_env_file, from_file);

    let _ = std::fs::remove_file(&tmp);

    // Missing all sources
    assert!(matches!(
        AssemblyApiKey::load_with_env(None, None, None),
        Err(AuthError::MissingKey)
    ));
}

#[test]
fn client_error_path_redacts_api_key() {
    let secret = "TEST_ERR_PATH_SECRET_12345";
    let key = AssemblyApiKey::from_raw(secret).unwrap();
    // Invalid scheme triggers immediate error without any network call
    let client = OpenAssemblyClient::with_endpoint(key, "http://[::1]:1/invalid").unwrap();
    let err = client
        .fetch_bills(&BillQuery::new("22", 1, 10))
        .expect_err("connection to closed local port must fail");
    let msg = err.to_string();
    assert!(!msg.contains(secret), "error leaked secret: {msg}");
}

#[test]
fn client_sends_user_agent_header_to_openapi_endpoint() {
    use std::io::{ErrorKind, Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local loopback listener");
    let addr = listener.local_addr().unwrap();
    // 기대값은 구현 상수(USER_AGENT)가 아니라 패키지 메타데이터에서 독립적으로 파생한다.
    let expected_ua = format!("klaw-bills/{}", env!("CARGO_PKG_VERSION"));

    let server = thread::spawn(move || {
        // 연결이 오지 않아도 테스트가 매달리지 않도록 accept 와 read 모두에 마감을 둔다.
        listener
            .set_nonblocking(true)
            .expect("set loopback listener nonblocking");
        let accept_deadline = Instant::now() + Duration::from_secs(5);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < accept_deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("accept loopback client: {e}"),
            }
        };
        stream
            .set_nonblocking(false)
            .expect("set loopback stream blocking");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set loopback read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .expect("set loopback write timeout");

        // TCP 분할로 헤더가 나뉘어 도착해도 헤더 종료(CRLF CRLF)까지 모은다.
        let mut req_bytes = Vec::new();
        let mut chunk = [0u8; 1024];
        while !req_bytes.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut chunk).expect("read HTTP request");
            if n == 0 {
                break;
            }
            req_bytes.extend_from_slice(&chunk[..n]);
        }
        let req_text = String::from_utf8_lossy(&req_bytes).to_string();

        let body = r#"{"nzmimeepazxkubdpn":[{"head":[{"list_total_count":0},{"RESULT":{"CODE":"INFO-000","MESSAGE":"정상 처리되었습니다."}}]},{"row":[]}]}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream
            .write_all(resp.as_bytes())
            .expect("write HTTP response");
        req_text
    });

    let secret = "SYNTHETIC_UA_TEST_KEY";
    let key = AssemblyApiKey::from_raw(secret).unwrap();
    let endpoint = format!("http://{addr}/portal/openapi/nzmimeepazxkubdpn");
    let client = OpenAssemblyClient::with_endpoint(key, endpoint).unwrap();
    let page = client
        .fetch_bills(&BillQuery::new("22", 1, 1))
        .expect("local loopback fetch should succeed");

    let req_text = server.join().expect("join loopback server thread");
    let ua_line = req_text
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("user-agent:"))
        .unwrap_or_else(|| panic!("missing User-Agent header in request:\n{req_text}"));
    let ua_value = ua_line.split_once(':').unwrap().1.trim();
    assert_eq!(ua_value, expected_ua);
    assert!(
        ua_value
            .strip_prefix("klaw-bills/")
            .is_some_and(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.')),
        "User-Agent must be klaw-bills/<version>, got {ua_value:?}"
    );
    assert_eq!(page.result_code, "INFO-000");
    assert!(!page.source_url_redacted.contains(secret));
}

#[test]
fn parse_openapi_fixture_with_sha256_provenance() {
    let bytes = std::fs::read(fixture_path("openapi_sample.json")).unwrap();
    let page = parse_open_assembly_response(
        &bytes,
        "https://open.assembly.go.kr/portal/openapi/nzmimeepazxkubdpn?KEY=[REDACTED]&AGE=22",
    )
    .unwrap();

    assert_eq!(page.total_count, 2);
    assert_eq!(page.result_code, "INFO-000");
    assert_eq!(page.payload_sha256.len(), 64);
    assert_eq!(page.items.len(), 2);

    let first = &page.items[0];
    assert_eq!(first.bill_no, "2200001");
    assert_eq!(first.bill_name, "개인정보 보호법 일부개정법률안");
    assert_eq!(first.propose_dt, CalendarDate::new(2026, 3, 15).unwrap());
    assert_eq!(first.committee.as_deref(), Some("정무위원회"));
    assert_eq!(first.proc_result.as_deref(), Some("계류"));
    assert_eq!(first.age, "22");

    let second = &page.items[1];
    assert_eq!(second.bill_no, "2200002");
    assert_eq!(second.proc_result, None);
}

#[test]
fn parse_openapi_error_envelope_fails_cleanly() {
    let body = r#"{"RESULT":{"CODE":"ERROR-300","MESSAGE":"필수 값이 누락되어 있습니다."}}"#.as_bytes();
    let err = parse_open_assembly_response(body, "fixture://error").unwrap_err();
    assert!(matches!(
        err,
        ClientError::ApiError { code, .. } if code == "ERROR-300"
    ));
}

#[test]
fn patcher_classifies_and_parses_all_ops_plus_addendum() {
    let doc = sample_doc();
    let body = std::fs::read_to_string(fixture_path("partial_amend_sample.txt")).unwrap();
    let eff = CalendarDate::new(2026, 7, 1).unwrap();

    assert_eq!(
        classify_bill("개인정보 보호법 일부개정법률안", &body),
        AmendmentKind::PartialAmend
    );
    assert_eq!(
        classify_bill("개인정보 보호법 전부개정법률안", ""),
        AmendmentKind::FullAmend
    );
    assert_eq!(
        classify_bill("인공지능 기본법안", "제1조(목적) 이 법은 ..."),
        AmendmentKind::Enact
    );

    let ops = parse_partial_amend_ops(&doc, &body, eff);
    assert_eq!(ops.len(), 5, "expected 4 partial ops + 1 transitional op: {ops:?}");

    assert_eq!(
        ops[0],
        PartialAmendOp::ReplaceSpan {
            target: parse_unit_coord(&doc, "제1조제1항").unwrap(),
            old_span: "기존 보호 기준".to_string(),
            new_span: "강화된 보호 기준".to_string(),
        }
    );
    assert_eq!(
        ops[1],
        PartialAmendOp::InsertUnit {
            target: parse_unit_coord(&doc, "제10조의2제2항").unwrap(),
            text: "② 개인정보처리자는 자동화된 결정에 대한 설명 요구권을 보장하여야 한다."
                .to_string(),
        }
    );
    assert_eq!(
        ops[2],
        PartialAmendOp::DeleteUnit {
            target: parse_unit_coord(&doc, "제15조제3항제2호").unwrap(),
        }
    );
    assert_eq!(
        ops[3],
        PartialAmendOp::RenumberUnit {
            from: parse_unit_coord(&doc, "제20조제2항").unwrap(),
            to: parse_unit_coord(&doc, "제20조제3항").unwrap(),
        }
    );
    assert_eq!(
        ops[4],
        PartialAmendOp::TransitionalCondition {
            target: UnitCoord(doc.clone(), "부칙".to_string(), None, None, None),
            condition_text:
                "제2조(경과조치) 이 법 시행 당시 종전의 규정에 따라 처리 중인 사안은 종전의 규정에 따른다."
                    .to_string(),
            effective_from: Some(CalendarDate::new(2026, 7, 1).unwrap()),
        }
    );
}

#[test]
fn jsonl_roundtrip_and_conservation_check() {
    let doc = sample_doc();
    let eff = CalendarDate::new(2026, 7, 1).unwrap();
    let body = std::fs::read_to_string(fixture_path("partial_amend_sample.txt")).unwrap();

    let patches = vec![
        build_legislative_patch(doc.clone(), "인공지능 기본법안", "", eff),
        build_legislative_patch(doc.clone(), "개인정보 보호법 전부개정법률안", "", eff),
        build_legislative_patch(doc, "개인정보 보호법 일부개정법률안", &body, eff),
    ];

    assert!(matches!(patches[0], LegislativePatch::EnactLaw { .. }));
    assert!(matches!(patches[1], LegislativePatch::FullAmendLaw { .. }));
    assert!(matches!(patches[2], LegislativePatch::PartialAmendOp { .. }));

    // Bad conservation must fail
    let mut bad_buf = Vec::new();
    let bad = Conservation {
        input: 3,
        ok: 2,
        failed: 0,
        skipped: 0,
    };
    assert!(write_bill_patch_jsonl(&mut bad_buf, &patches, bad).is_err());

    // Valid conservation succeeds and round-trips cleanly
    let mut buf = Vec::new();
    let good = Conservation {
        input: 3,
        ok: 3,
        failed: 0,
        skipped: 0,
    };
    write_bill_patch_jsonl(&mut buf, &patches, good).unwrap();

    let serialized = String::from_utf8(buf).unwrap();
    let (header, decoded) = read_bill_patch_jsonl(&serialized).unwrap();
    assert_eq!(header.schema_id, BILL_PATCH_SCHEMA_ID);
    assert_eq!(header.producer, BILL_PATCH_PRODUCER);
    assert_eq!(header.expected_rows, 3);
    assert_eq!(decoded, patches);
}

#[test]
fn crosscheck_reports_verified_baseline_mismatch_and_needs_review() {
    let doc = sample_doc();
    let t_verified = parse_unit_coord(&doc, "제1조제1항").unwrap();
    let t_baseline = parse_unit_coord(&doc, "제2조제1항").unwrap();
    let t_review = parse_unit_coord(&doc, "제3조제1항").unwrap();

    let mut baseline = BTreeMap::new();
    baseline.insert(
        unit_coord_key(&t_verified),
        "① 이 법은 기존 보호 기준을 정한다.".to_string(),
    );
    baseline.insert(
        unit_coord_key(&t_baseline),
        "① 현행 스냅샷 조문 A.".to_string(),
    );
    baseline.insert(
        unit_coord_key(&t_review),
        "① 원래 문구 X를 적용한다.".to_string(),
    );

    let ops = vec![
        PartialAmendOp::ReplaceSpan {
            target: t_verified.clone(),
            old_span: "기존 보호 기준".to_string(),
            new_span: "강화된 보호 기준".to_string(),
        },
        PartialAmendOp::ReplaceSpan {
            target: t_review.clone(),
            old_span: "원래 문구 X".to_string(),
            new_span: "개정 문구 Y".to_string(),
        },
    ];

    let table_rows = vec![
        ComparisonRow {
            target: t_verified.clone(),
            current_text: "①  이 법은 기존 보호 기준을 정한다.".to_string(),
            amended_text: "① 이 법은 강화된 보호 기준을 정한다.".to_string(),
        },
        ComparisonRow {
            target: t_baseline.clone(),
            current_text: "① 타법개정으로 달라진 대비표 현행 문구 B.".to_string(),
            amended_text: "① 개정안 문구.".to_string(),
        },
        ComparisonRow {
            target: t_review.clone(),
            current_text: "① 원래 문구 X를 적용한다.".to_string(),
            amended_text: "① 대비표에 추가 오타가 있는 개정 문구 Z를 적용한다.".to_string(),
        },
    ];

    let outcomes = cross_check_against_table(&baseline, &ops, &table_rows);
    assert_eq!(outcomes.len(), 3);
    assert_eq!(outcomes[0].status, CrossCheckStatus::Verified);
    assert!(matches!(
        outcomes[1].status,
        CrossCheckStatus::BaselineMismatch { .. }
    ));
    assert!(matches!(
        outcomes[2].status,
        CrossCheckStatus::NeedsReview { .. }
    ));
}

#[test]
fn addendum_parses_cross_statute_amendments_and_extended_conditions() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
제3조제1항 중 \"옛 기준\"을 \"새 기준\"으로 한다.
제4조(다른 법률의 언급) 이 법에서 정하지 않은 사항은 「전자정부법」 제2조에 따른다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제2조(적용례) 제3조제1항의 개정규정은 이 법 시행 후 최초로 신청하는 건부터 적용한다.
제3조(다른 법률의 개정)
① 「전자정부법」 일부를 다음과 같이 개정한다.
제10조제2항 중 \"종전 시스템\"을 \"통합 시스템\"으로 한다.
제12조제1항을 삭제한다.
② 「정보통신망 이용촉진 및 정보보호 등에 관한 법률」 일부를 다음과 같이 개정한다.
제22조제3항을 다음과 같이 신설한다.
③ 사업자는 변경 내용을 지체 없이 통지하여야 한다.
제25조제1항을 제25조제2항으로 한다.
제4조(경과조치) 이 법 시행 당시 종전의 예에 따라 처리한 사항은 유효한 것으로 본다.
제5조(유효기간) 제3조제1항은 2028년 12월 31일까지 효력을 잃는다.
";

    let primary_ops = parse_partial_amend_ops(&doc, body, default_eff);
    // 1 body replace + 3 addendum transitional/application/expiry ops (cross-statute directives must NOT leak here)
    assert_eq!(primary_ops.len(), 4, "unexpected primary ops: {primary_ops:?}");
    assert!(matches!(primary_ops[0], PartialAmendOp::ReplaceSpan { .. }));
    assert!(matches!(
        &primary_ops[1],
        PartialAmendOp::TransitionalCondition { condition_text, effective_from, .. }
            if condition_text.contains("적용례")
                && *effective_from == Some(CalendarDate::new(2026, 9, 1).unwrap())
    ));
    assert!(matches!(
        &primary_ops[2],
        PartialAmendOp::TransitionalCondition { condition_text, .. }
            if condition_text.contains("종전의 예")
    ));
    assert!(matches!(
        &primary_ops[3],
        PartialAmendOp::TransitionalCondition { condition_text, effective_from, .. }
            if condition_text.contains("효력을 잃는다")
                && *effective_from == Some(CalendarDate::new(2026, 9, 1).unwrap())
    ));

    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    assert_eq!(cross.len(), 2, "expected 2 target statutes: {cross:?}");

    assert_eq!(cross[0].addendum_article, "제3조");
    assert_eq!(cross[0].target_statute, "전자정부법");
    assert_eq!(cross[0].target_doc.raw_id, "statute:전자정부법");
    assert_eq!(cross[0].effective_date, CalendarDate::new(2026, 9, 1).unwrap());
    assert_eq!(cross[0].operations.len(), 2);
    assert!(matches!(cross[0].operations[0], PartialAmendOp::ReplaceSpan { .. }));
    assert!(matches!(cross[0].operations[1], PartialAmendOp::DeleteUnit { .. }));

    assert_eq!(cross[1].target_statute, "정보통신망 이용촉진 및 정보보호 등에 관한 법률");
    assert_eq!(cross[1].operations.len(), 2);
    assert!(matches!(
        &cross[1].operations[0],
        PartialAmendOp::InsertUnit { text, .. } if text.contains("지체 없이 통지")
    ));
    assert!(matches!(cross[1].operations[1], PartialAmendOp::RenumberUnit { .. }));

    let cross_patches = build_cross_statute_patches(&doc, body, default_eff);
    assert_eq!(cross_patches.len(), 2);
    let all_patches = build_all_legislative_patches(
        doc,
        "개인정보 보호법 일부개정법률안",
        body,
        default_eff,
    );
    assert_eq!(all_patches.len(), 3);
}

#[test]
fn addendum_cross_statute_negative_control_ignores_body_mentions() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 5, 1).unwrap();
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
제5조(다른 법률과의 관계) 이 법은 「전자정부법」 제3조에 우선하여 적용한다.
제6조제1항 중 \"기관\"을 \"행정기관\"으로 한다.
부칙
제1조(시행일) 이 법은 공포한 날부터 시행한다.
";

    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    assert!(cross.is_empty(), "body reference must not be parsed as cross-statute amendment: {cross:?}");
    let ops = parse_partial_amend_ops(&doc, body, default_eff);
    assert_eq!(ops.len(), 1);
}

#[test]
fn addendum_expiry_date_does_not_leak_and_insert_heading_not_truncated() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();
    // 유효기간 (expiry 2028-12-31) precedes both the cross-statute article and
    // a later 경과조치; 시행일 (2026-09-01) must remain their effective date.
    // Inserted units start with their own article heading in body and 부칙.
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
제3조를 다음과 같이 신설한다.
제3조(정의) 이 법에서 사용하는 용어의 뜻은 다음과 같다.
1. \"개인정보\"란 살아 있는 개인에 관한 정보를 말한다.
제4조제1항을 삭제한다.
부칙
제1조(유효기간) 제3조는 2028년 12월 31일까지 효력을 잃는다.
제2조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제3조(다른 법률의 개정)
① 「전자정부법」 일부를 다음과 같이 개정한다.
제10조를 다음과 같이 신설한다.
제10조(전자문서) 행정기관은 전자문서를 작성할 수 있다.
② 「주민등록법」 일부를 다음과 같이 개정한다.
제11조제1항 중 \"시장\"을 \"구청장\"으로 한다.
제4조(경과조치) 이 법 시행 당시 종전의 예에 따라 처리한 사항은 유효한 것으로 본다.
";
    let ops = parse_partial_amend_ops(&doc, body, default_eff);
    // Positive: body insert keeps heading + item line (not truncated at heading).
    assert!(matches!(
        &ops[0],
        PartialAmendOp::InsertUnit { text, .. }
            if text.contains("제3조(정의)") && text.contains("살아 있는 개인")
    ), "body insert truncated: {ops:?}");
    assert!(matches!(ops[1], PartialAmendOp::DeleteUnit { .. }));
    // Expiry date stays on its own condition only.
    assert!(matches!(
        &ops[2],
        PartialAmendOp::TransitionalCondition { effective_from, .. }
            if *effective_from == Some(CalendarDate::new(2026, 9, 1).unwrap())
    ));
    // Negative control: later 경과조치 gets 시행일, not the expiry date.
    assert!(matches!(
        &ops[3],
        PartialAmendOp::TransitionalCondition { condition_text, effective_from, .. }
            if condition_text.contains("경과조치")
                && *effective_from == Some(CalendarDate::new(2026, 9, 1).unwrap())
    ), "expiry leaked into 경과조치: {ops:?}");

    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    assert_eq!(cross.len(), 2, "{cross:?}");
    // Negative control: cross-statute effective date is 시행일, not expiry.
    assert_eq!(cross[0].effective_date, CalendarDate::new(2026, 9, 1).unwrap());
    assert_eq!(cross[0].target_doc.eff_date, CalendarDate::new(2026, 9, 1).unwrap());
    // Positive: cross insert keeps its own heading line.
    assert!(matches!(
        &cross[0].operations[0],
        PartialAmendOp::InsertUnit { text, .. }
            if text.contains("제10조(전자문서)") && text.contains("전자문서를 작성")
    ), "cross insert truncated: {cross:?}");
    assert_eq!(cross[1].effective_date, CalendarDate::new(2026, 9, 1).unwrap());
}

#[test]
fn addendum_same_line_abolition_proviso_and_false_start_controls() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();
    // Same-line header+target+directive, abolition block, 다만 proviso,
    // 경과조치 기준일, and a body line starting with 부칙 that is not a heading.
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙 제1조에 따라 정하는 사항은 대통령령으로 정한다.
제3조제1항 중 \"옛 기준\"을 \"새 기준\"으로 한다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
다만, 제3조의 개정규정은 2027년 1월 1일부터 시행한다.
제2조(경과조치) 2020년 1월 1일 당시 종전의 예에 따라 처리한 사항은 유효한 것으로 본다.
제3조(다른 법률의 개정) ① 「전자정부법」 일부를 다음과 같이 개정한다. 제10조제2항 중 \"종전\"을 \"통합\"으로 한다.
제4조(다른 법률의 폐지)
① 「구 전자정부법」은 폐지한다.
";
    let ops = parse_partial_amend_ops(&doc, body, default_eff);
    // Body directive after the false 부칙 start is preserved; 경과조치
    // effective_from is 시행일, not its 2020 기준일 nor the 다만 date.
    assert!(matches!(ops[0], PartialAmendOp::ReplaceSpan { .. }), "{ops:?}");
    assert!(matches!(
        &ops[1],
        PartialAmendOp::TransitionalCondition { effective_from, .. }
            if *effective_from == Some(CalendarDate::new(2026, 9, 1).unwrap())
    ), "{ops:?}");

    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    assert_eq!(cross.len(), 2, "{cross:?}");
    assert_eq!(cross[0].target_statute, "전자정부법");
    assert_eq!(cross[0].effective_date, CalendarDate::new(2026, 9, 1).unwrap());
    assert!(matches!(cross[0].operations[0], PartialAmendOp::ReplaceSpan { .. }));
    // Abolition is preserved explicitly, not silently dropped.
    assert_eq!(cross[1].target_statute, "구 전자정부법");
    assert!(matches!(
        &cross[1].operations[0],
        PartialAmendOp::TransitionalCondition { condition_text, .. }
            if condition_text.contains("폐지한다")
    ));
}

#[test]
fn addendum_cross_statute_unquoted_statute_names_are_parsed() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();
    // Real statutes and bills usually write the amended statute without 「」, often on the
    // same line as the article header.
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제2조(다른 법률의 개정) ① 전자정부법 일부를 다음과 같이 개정한다.
제10조제2항 중 \"종전 시스템\"을 \"통합 시스템\"으로 한다.
② 정보통신망 이용촉진 및 정보보호 등에 관한 법률 일부를 다음과 같이 개정한다.
제22조제3항 중 \"기존\"을 \"변경\"으로 한다.
③ 법률 제19910호 해양이용영향평가법 일부를 다음과 같이 개정한다.
제9조제1항 중 \"기존 절차\"를 \"변경 절차\"로 한다.
제3조(다른 법률의 폐지)
① 구 전자정부법은 폐지한다.
";

    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    assert_eq!(cross.len(), 4, "unquoted target clauses must not be dropped: {cross:?}");
    assert_eq!(cross[0].target_statute, "전자정부법");
    assert_eq!(cross[0].effective_date, CalendarDate::new(2026, 9, 1).unwrap());
    assert_eq!(cross[0].operations.len(), 1);
    assert!(matches!(cross[0].operations[0], PartialAmendOp::ReplaceSpan { .. }));

    assert_eq!(
        cross[1].target_statute,
        "정보통신망 이용촉진 및 정보보호 등에 관한 법률"
    );
    assert_eq!(cross[1].operations.len(), 1);

    assert_eq!(cross[2].target_statute, "해양이용영향평가법");
    assert_eq!(cross[2].operations.len(), 1);

    assert_eq!(cross[3].target_statute, "구 전자정부법");
    assert!(matches!(
        &cross[3].operations[0],
        PartialAmendOp::TransitionalCondition { condition_text, .. }
            if condition_text.contains("폐지한다")
    ));

    let ops = parse_partial_amend_ops(&doc, body, default_eff);
    assert!(ops.is_empty(), "cross-statute directives must not leak into primary ops: {ops:?}");
}

#[test]
fn addendum_cross_statute_insert_keeps_keyword_titles_and_second_heading() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제2조(다른 법률의 개정)
① 「전자정부법」 일부를 다음과 같이 개정한다.
제5조를 다음과 같이 신설한다.
제5조(다른 법률과의 관계) 이 법은 다른 법률에 우선한다.
제11조(신고) 사업자는 변경을 신고하여야 한다.
제25조제1항을 삭제한다.
제3조(다른 법령과의 관계) 이 법 시행 당시 종전의 규정에 따른다.
";

    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    assert_eq!(cross.len(), 1, "{cross:?}");
    assert_eq!(cross[0].operations.len(), 2, "{:?}", cross[0].operations);
    match &cross[0].operations[0] {
        PartialAmendOp::InsertUnit { text, .. } => {
            assert!(
                text.contains("제5조(다른 법률과의 관계) 이 법은 다른 법률에 우선한다."),
                "keyword title dropped: {text:?}"
            );
            assert!(text.contains("제11조(신고)"), "second heading dropped: {text:?}");
            assert!(
                !text.contains("다른 법령과의 관계"),
                "next 부칙 article must end the inserted body: {text:?}"
            );
        }
        other => panic!("expected InsertUnit, got {other:?}"),
    }
    assert!(matches!(cross[0].operations[1], PartialAmendOp::DeleteUnit { .. }));
}

#[test]
fn addendum_effective_date_ignores_article_internal_from_sijeong_dates() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(경과조치) ① 제5조의 개정규정은 2027년 1월 1일부터 시행되는 사업부터 적용하며 종전의 예에 따른다.
제2조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제3조(다른 법률의 개정) ① 전자정부법 일부를 다음과 같이 개정한다.
제10조제2항 중 \"종전\"을 \"통합\"으로 한다.
";

    let ops = parse_partial_amend_ops(&doc, body, default_eff);
    assert!(ops.iter().any(|op| matches!(
        op,
        PartialAmendOp::TransitionalCondition { effective_from, .. }
            if *effective_from == Some(CalendarDate::new(2026, 9, 1).unwrap())
    )), "{ops:?}");
    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    assert_eq!(cross.len(), 1);
    assert_eq!(cross[0].effective_date, CalendarDate::new(2026, 9, 1).unwrap());

    let relative = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(적용례) 2027년 1월 1일부터 시행되는 사업에 적용한다.
제2조(시행일) 이 법은 공포 후 6개월이 경과한 날부터 시행한다.
";
    let cross_rel = parse_addendum_cross_statute_amendments(&doc, relative, default_eff);
    assert!(cross_rel.is_empty());
    let ops_rel = parse_partial_amend_ops(&doc, relative, default_eff);
    assert!(matches!(
        &ops_rel[0],
        PartialAmendOp::TransitionalCondition { effective_from, .. }
            if *effective_from == Some(default_eff)
    ), "{ops_rel:?}");
}

#[test]
fn addendum_start_with_spaced_buchik_article_form_is_accepted() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부 칙 제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
부 칙 제2조(다른 법률의 개정) ① 전자정부법 일부를 다음과 같이 개정한다.
제10조제2항 중 \"종전\"을 \"통합\"으로 한다.
";

    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    assert_eq!(cross.len(), 1, "{cross:?}");
    assert_eq!(cross[0].target_statute, "전자정부법");
    assert_eq!(cross[0].effective_date, CalendarDate::new(2026, 9, 1).unwrap());
    let ops = parse_partial_amend_ops(&doc, body, default_eff);
    assert!(ops.is_empty(), "cross-statute directives must not leak into primary ops: {ops:?}");
}

#[test]
fn addendum_same_line_multiple_directives_are_all_kept() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제2조(다른 법률의 개정) ① 「전자정부법」 일부를 다음과 같이 개정한다. 제10조제2항 중 \"종전\"을 \"통합\"으로 한다. 제11조제1항을 삭제한다.
";

    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    assert_eq!(cross.len(), 1, "{cross:?}");
    assert_eq!(cross[0].operations.len(), 2, "{:?}", cross[0].operations);
    assert!(matches!(cross[0].operations[0], PartialAmendOp::ReplaceSpan { .. }));
    assert!(matches!(cross[0].operations[1], PartialAmendOp::DeleteUnit { .. }));
}

#[test]
fn addendum_multiple_abolished_statutes_become_separate_entries() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제2조(다른 법률의 폐지)
① 「구 전자정부법」 및 「구 주민등록법」은 폐지한다.
";

    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    assert_eq!(cross.len(), 2, "{cross:?}");
    assert_eq!(cross[0].target_statute, "구 전자정부법");
    assert_eq!(cross[1].target_statute, "구 주민등록법");
    for entry in &cross {
        assert!(matches!(
            &entry.operations[0],
            PartialAmendOp::TransitionalCondition { condition_text, .. }
                if condition_text.contains("폐지한다")
        ));
    }
}

#[test]
fn addendum_abolish_does_not_capture_ordinary_sentence() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제2조(다른 법률의 개정) ① 「전자정부법」 일부를 다음과 같이 개정한다.
이 사업을 폐지한다.
제10조제2항 중 \"종전\"을 \"통합\"으로 한다.
";

    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    assert_eq!(cross.len(), 1, "{cross:?}");
    assert_eq!(cross[0].target_statute, "전자정부법");
    assert_eq!(cross[0].operations.len(), 1, "{:?}", cross[0].operations);
    assert!(matches!(cross[0].operations[0], PartialAmendOp::ReplaceSpan { .. }));
}

#[test]
fn insert_boundary_same_number_addendum_article_and_branch_addendum_controls() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();

    // Case A: inserted target number (제3조) collides with the bill's next 부칙 article (제3조).
    // First 제3조(신고) is own heading (kept); following 제3조(경과조치) is 부칙 boundary (not swallowed).
    let body_same_no = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제2조(다른 법률의 개정)
① 「전자정부법」 일부를 다음과 같이 개정한다.
제3조를 다음과 같이 신설한다.
제3조(신고) 사업자는 변경 사항을 지체 없이 신고하여야 한다.
제3조(경과조치) 이 법 시행 당시 종전의 예에 따라 한 신고는 유효한 것으로 본다.
";
    let cross_a = parse_addendum_cross_statute_amendments(&doc, body_same_no, default_eff);
    assert_eq!(cross_a.len(), 1, "{cross_a:?}");
    assert_eq!(cross_a[0].operations.len(), 1, "{:?}", cross_a[0].operations);
    match &cross_a[0].operations[0] {
        PartialAmendOp::InsertUnit { text, .. } => {
            assert!(
                text.contains("제3조(신고) 사업자는 변경 사항을 지체 없이 신고하여야 한다."),
                "own heading must be preserved: {text:?}"
            );
            assert!(
                !text.contains("경과조치"),
                "subsequent 부칙 제3조(경과조치) must not be swallowed: {text:?}"
            );
        }
        other => panic!("expected InsertUnit, got {other:?}"),
    }
    let primary_a = parse_partial_amend_ops(&doc, body_same_no, default_eff);
    assert_eq!(
        primary_a.len(),
        1,
        "부칙 제3조(경과조치) must still be emitted on primary bill: {primary_a:?}"
    );
    assert!(matches!(
        &primary_a[0],
        PartialAmendOp::TransitionalCondition { condition_text, .. }
            if condition_text.contains("제3조(경과조치)")
    ));

    // Case B: branched addendum article `제2조의2(다른 법률의 개정)` followed by a general-title
    // next addendum article `제3조(준비행위)` (and `제2조의3(준비행위)` variant).
    for next_hdr in [
        "제3조(준비행위) 행정기관은 이 법 시행 전에 필요한 준비행위를 할 수 있다.",
        "제2조의3(준비행위) 행정기관은 이 법 시행 전에 필요한 준비행위를 할 수 있다.",
    ] {
        let body_branch = format!(
            "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제2조의2(다른 법률의 개정)
① 「전자정부법」 일부를 다음과 같이 개정한다.
제3조를 다음과 같이 신설한다.
제3조(신고) 사업자는 변경 사항을 신고하여야 한다.
{next_hdr}
"
        );
        let cross_b = parse_addendum_cross_statute_amendments(&doc, &body_branch, default_eff);
        assert_eq!(cross_b.len(), 1, "{cross_b:?}");
        match &cross_b[0].operations[0] {
            PartialAmendOp::InsertUnit { text, .. } => {
                assert!(text.contains("제3조(신고)"), "missing own heading: {text:?}");
                assert!(
                    !text.contains("준비행위"),
                    "general-title next 부칙 article swallowed after 제2조의2: {text:?}"
                );
            }
            other => panic!("expected InsertUnit, got {other:?}"),
        }
    }
}

#[test]
fn same_line_numbered_directives_and_insert_combinations_preserve_all_ops() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();

    // Positive A: numbered directives on one line (`1. … 2. …`).
    let numbered = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제2조(다른 법률의 개정) ① 「전자정부법」 일부를 다음과 같이 개정한다.
1. 제10조제2항 중 \"종전\"을 \"통합\"으로 한다. 2. 제11조제1항을 삭제한다.
";
    let cross_num = parse_addendum_cross_statute_amendments(&doc, numbered, default_eff);
    assert_eq!(cross_num.len(), 1, "{cross_num:?}");
    assert_eq!(
        cross_num[0].operations.len(),
        2,
        "second numbered directive dropped: {:?}",
        cross_num[0].operations
    );
    assert!(matches!(
        cross_num[0].operations[0],
        PartialAmendOp::ReplaceSpan { .. }
    ));
    assert!(matches!(
        cross_num[0].operations[1],
        PartialAmendOp::DeleteUnit { .. }
    ));

    // Positive B: insert + delete on the same line (both bare and with inline body + numbering).
    let insert_combo = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
제5조를 다음과 같이 신설한다. 제6조제1항을 삭제한다.
1. 제7조를 다음과 같이 신설한다. 제7조(신고) 사업자는 신고하여야 한다. 2. 제8조제1항을 삭제한다.
";
    let ops = parse_partial_amend_ops(&doc, insert_combo, default_eff);
    assert_eq!(ops.len(), 4, "insert+delete combo lost op: {ops:?}");
    assert!(matches!(
        &ops[0],
        PartialAmendOp::InsertUnit { target, text } if target.1 == "제5조" && text.is_empty()
    ));
    assert!(matches!(
        &ops[1],
        PartialAmendOp::DeleteUnit { target } if target.1 == "제6조" && target.2 == Some(1)
    ));
    assert!(matches!(
        &ops[2],
        PartialAmendOp::InsertUnit { target, text }
            if target.1 == "제7조" && text.contains("제7조(신고) 사업자는 신고하여야 한다.") && !text.contains("제8조")
    ));
    assert!(matches!(
        &ops[3],
        PartialAmendOp::DeleteUnit { target } if target.1 == "제8조" && target.2 == Some(1)
    ));

    // Negative control: quoted directive-like text inside ReplaceSpan must not be split mid-quote.
    let quoted_guard = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
제10조제2항 중 \"제1조를 삭제한다.\"를 \"제2조를 다음과 같이 신설한다.\"로 한다. 제11조제1항을 삭제한다.
";
    let guarded_ops = parse_partial_amend_ops(&doc, quoted_guard, default_eff);
    assert_eq!(guarded_ops.len(), 2, "{guarded_ops:?}");
    assert!(matches!(
        &guarded_ops[0],
        PartialAmendOp::ReplaceSpan { old_span, new_span, .. }
            if old_span == "제1조를 삭제한다." && new_span == "제2조를 다음과 같이 신설한다."
    ));
    assert!(matches!(
        &guarded_ops[1],
        PartialAmendOp::DeleteUnit { target } if target.1 == "제11조"
    ));
}

#[test]
fn quoted_abolish_rejects_qualified_non_statute_sentences_and_keeps_following_ops() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제2조(다른 법률의 개정 및 폐지)
① 「전자정부법」 일부를 다음과 같이 개정한다.
제10조제2항 중 \"종전\"을 \"통합\"으로 한다.
「전자정부법」에 따른 「정보화위원회」는 폐지한다.
「정보화추진위원회」는 폐지한다.
제11조제1항을 삭제한다.
② 「구 주민등록법」은 폐지한다.
";

    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    // Negative: neither `「전자정부법」에 따른 「정보화위원회」는 폐지한다.` nor `「정보화추진위원회」는 폐지한다.`
    // may create false abolition blocks or flush `전자정부법` before `제11조제1항을 삭제한다.`.
    // Positive: `② 「구 주민등록법」은 폐지한다.` is still captured as a real statute abolition.
    assert_eq!(cross.len(), 2, "unexpected cross-statute entries: {cross:?}");
    assert_eq!(cross[0].target_statute, "전자정부법");
    assert_eq!(
        cross[0].operations.len(),
        2,
        "following delete op lost after committee abolition sentence: {:?}",
        cross[0].operations
    );
    assert!(matches!(
        cross[0].operations[0],
        PartialAmendOp::ReplaceSpan { .. }
    ));
    assert!(matches!(
        cross[0].operations[1],
        PartialAmendOp::DeleteUnit { .. }
    ));
    assert_eq!(cross[1].target_statute, "구 주민등록법");
    assert!(matches!(
        &cross[1].operations[0],
        PartialAmendOp::TransitionalCondition { condition_text, .. }
            if condition_text.contains("폐지한다")
    ));
}

#[test]
fn effective_date_ignores_leading_proviso_on_header_and_body_lines() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();

    // Case A: Proviso sentence precedes main effective-date sentence on the 시행일 header line.
    let proviso_first_header = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 다만, 제5조는 2027년 1월 1일부터 시행한다. 이 법은 2026년 9월 1일부터 시행한다.
제2조(다른 법률의 개정) ① 전자정부법 일부를 다음과 같이 개정한다.
제10조제2항 중 \"종전\"을 \"통합\"으로 한다.
";
    let cross_a =
        parse_addendum_cross_statute_amendments(&doc, proviso_first_header, default_eff);
    assert_eq!(cross_a.len(), 1);
    assert_eq!(
        cross_a[0].effective_date,
        CalendarDate::new(2026, 9, 1).unwrap(),
        "leading 다만 proviso date on header line leaked into default effective_date"
    );

    // Case B: Proviso on header line, main sentence on next line; plus proviso-only + relative main.
    let proviso_split_lines = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 다만, 제5조는 2027년 1월 1일부터 시행한다.
이 법은 2026년 10월 15일부터 시행한다.
제2조(다른 법률의 개정) ① 전자정부법 일부를 다음과 같이 개정한다.
제10조제2항 중 \"종전\"을 \"통합\"으로 한다.
";
    let cross_b =
        parse_addendum_cross_statute_amendments(&doc, proviso_split_lines, default_eff);
    assert_eq!(
        cross_b[0].effective_date,
        CalendarDate::new(2026, 10, 15).unwrap()
    );

    let proviso_with_relative_main = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 다만, 제5조는 2027년 1월 1일부터 시행한다. 이 법은 공포한 날부터 시행한다.
제2조(다른 법률의 개정) ① 전자정부법 일부를 다음과 같이 개정한다.
제10조제2항 중 \"종전\"을 \"통합\"으로 한다.
";
    let cross_c =
        parse_addendum_cross_statute_amendments(&doc, proviso_with_relative_main, default_eff);
    assert_eq!(
        cross_c[0].effective_date, default_eff,
        "proviso date must never substitute for relative main effective date"
    );
}

#[test]
fn unquoted_multi_statute_abolition_splits_statutes_without_breaking_conjunctive_titles() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제2조(다른 법률의 폐지)
① 구 전자정부법 및 구 주민등록법은 폐지한다.
② 법률 제100호 구 행정절차법, 정보통신망 이용촉진 및 정보보호 등에 관한 법률 및 초ㆍ중등교육법은 폐지한다.
종전의 법률은 폐지한다.
";

    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    let targets: Vec<&str> = cross.iter().map(|c| c.target_statute.as_str()).collect();
    assert_eq!(
        targets,
        vec![
            "구 전자정부법",
            "구 주민등록법",
            "구 행정절차법",
            "정보통신망 이용촉진 및 정보보호 등에 관한 법률",
            "초ㆍ중등교육법",
        ],
        "unquoted multi-statute abolition split mismatch: {cross:?}"
    );
}

#[test]
fn bill_fixture_conservation_accounts_skipped_failed_ok_and_rejects_vacuous_cli_output() {
    use klaw_bills::patcher::{parse_bill_fixture_with_conservation, PatcherError};
    use std::process::Command;

    let doc = sample_doc();
    let eff = CalendarDate::new(2026, 7, 1).unwrap();
    let valid_body = std::fs::read_to_string(fixture_path("partial_amend_sample.txt")).unwrap();

    // Positive: valid partial-amendment fixture -> ok = 1, failed = 0, skipped = 0.
    let (ok_patches, ok_cons) = parse_bill_fixture_with_conservation(
        doc.clone(),
        "개인정보 보호법 일부개정법률안",
        &valid_body,
        eff,
    );
    assert_eq!(
        ok_cons,
        Conservation {
            input: 1,
            ok: 1,
            failed: 0,
            skipped: 0,
        }
    );
    let mut ok_buf = Vec::new();
    write_bill_patch_jsonl(&mut ok_buf, &ok_patches, ok_cons).unwrap();

    // Negative 1: empty / whitespace-only body -> skipped = 1, write_bill_patch_jsonl rejects.
    let (skip_patches, skip_cons) = parse_bill_fixture_with_conservation(
        doc.clone(),
        "개인정보 보호법 일부개정법률안",
        "   \n\t  ",
        eff,
    );
    assert!(skip_patches.is_empty());
    assert_eq!(
        skip_cons,
        Conservation {
            input: 1,
            ok: 0,
            failed: 0,
            skipped: 1,
        }
    );
    let mut skip_buf = Vec::new();
    assert!(matches!(
        write_bill_patch_jsonl(&mut skip_buf, &skip_patches, skip_cons),
        Err(PatcherError::VacuousOutput {
            ok: 0,
            failed: 0,
            skipped: 1,
            ..
        })
    ));

    // Negative 2: non-empty partial-amendment body with zero parseable ops -> failed = 1.
    let (fail_patches, fail_cons) = parse_bill_fixture_with_conservation(
        doc,
        "개인정보 보호법 일부개정법률안",
        "유효한 개정 지시문이 하나도 없는 깨진 본문입니다.\n",
        eff,
    );
    assert!(fail_patches.is_empty());
    assert_eq!(
        fail_cons,
        Conservation {
            input: 1,
            ok: 0,
            failed: 1,
            skipped: 0,
        }
    );
    let mut fail_buf = Vec::new();
    assert!(matches!(
        write_bill_patch_jsonl(&mut fail_buf, &fail_patches, fail_cons),
        Err(PatcherError::VacuousOutput {
            ok: 0,
            failed: 1,
            skipped: 0,
            ..
        })
    ));

    // End-to-end CLI verification on `klaw-bills parse-fixture --bill-text`.
    let bin = bin_path();
    let pid = std::process::id();
    let empty_file = std::env::temp_dir().join(format!("klaw_bills_empty_{pid}.txt"));
    let broken_file = std::env::temp_dir().join(format!("klaw_bills_broken_{pid}.txt"));
    std::fs::write(&empty_file, "  \n").unwrap();
    std::fs::write(&broken_file, "개정 지시문이 없는 일부개정 텍스트\n").unwrap();

    let ok_run = Command::new(&bin)
        .args([
            "parse-fixture",
            "--bill-text",
            fixture_path("partial_amend_sample.txt").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(ok_run.status.success(), "valid fixture CLI failed: {ok_run:?}");

    let empty_run = Command::new(&bin)
        .args(["parse-fixture", "--bill-text", empty_file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        !empty_run.status.success(),
        "empty fixture CLI must not silently succeed"
    );

    let broken_run = Command::new(&bin)
        .args([
            "parse-fixture",
            "--bill-text",
            broken_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        !broken_run.status.success(),
        "unparseable partial-amend fixture CLI must not silently succeed"
    );

    let _ = std::fs::remove_file(&empty_file);
    let _ = std::fs::remove_file(&broken_file);
}

#[test]
fn insert_non_colliding_own_heading_with_addendum_keyword_title_is_preserved() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();

    // Positive: under 부칙 제2조 (`next` = 제3조 / 제2조의2), inserting 제5조(적용례) and
    // inline 제6조(유효기간) keeps their own headings and bodies; Negative: real 부칙 제3조(경과조치)
    // still terminates the block without being swallowed.
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제2조(다른 법률의 개정)
① 「전자정부법」 일부를 다음과 같이 개정한다.
제5조를 다음과 같이 신설한다.
제5조(적용례) 이 조는 2026년 1월 1일 이후 신고분부터 적용한다.
제6조를 다음과 같이 신설한다. 제6조(유효기간) 이 조는 2029년 12월 31일까지 효력을 가진다.
제3조(경과조치) 이 법 시행 당시 종전의 예에 따른다.
";
    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    assert_eq!(cross.len(), 1, "{cross:?}");
    assert_eq!(cross[0].operations.len(), 2, "{:?}", cross[0].operations);
    assert!(matches!(
        &cross[0].operations[0],
        PartialAmendOp::InsertUnit { target, text }
            if target.1 == "제5조"
                && text.contains("제5조(적용례) 이 조는 2026년 1월 1일 이후 신고분부터 적용한다.")
    ));
    assert!(matches!(
        &cross[0].operations[1],
        PartialAmendOp::InsertUnit { target, text }
            if target.1 == "제6조"
                && text.contains("제6조(유효기간) 이 조는 2029년 12월 31일까지 효력을 가진다.")
                && !text.contains("경과조치")
    ));
}

#[test]
fn same_line_abolition_before_target_amendment_and_directive_splits_in_order() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();

    // Positive: `폐지한다.` precedes `개정한다.` + directive on a single line; both blocks and
    // their clean statute names must be preserved in order.
    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제2조(다른 법률의 개정 및 폐지) ① 「구 주민등록법」은 폐지한다. ② 「전자정부법」 일부를 다음과 같이 개정한다. 제10조제1항을 삭제한다.
";
    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    assert_eq!(cross.len(), 2, "{cross:?}");
    assert_eq!(cross[0].target_statute, "구 주민등록법");
    assert!(matches!(
        &cross[0].operations[0],
        PartialAmendOp::TransitionalCondition { condition_text, .. }
            if condition_text.contains("폐지한다")
    ));
    assert_eq!(cross[1].target_statute, "전자정부법");
    assert_eq!(cross[1].operations.len(), 1);
    assert!(matches!(
        &cross[1].operations[0],
        PartialAmendOp::DeleteUnit { target } if target.1 == "제10조" && target.2 == Some(1)
    ));
}

#[test]
fn abolish_accepts_jongjeon_and_outer_gu_strips_promulgation_parens_and_splits_attached_gwa_wa() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();

    let body = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 이 법은 2026년 9월 1일부터 시행한다.
제2조(다른 법률의 폐지)
① 종전의 「전자정부법」은 폐지한다.
② 종전의 주민등록법은 폐지한다.
③ 이 법 시행 전의 「행정절차법」은 폐지한다.
④ 구 「정보통신망법」은 폐지한다.
⑤ 구 전자정부법(법률 제123호)과 구 주민등록법(법률 제456호)은 폐지한다.
⑥ 구 서울특별시 조례와 구 부산광역시 조례는 폐지한다.
⑦ 자본시장과 금융투자업에 관한 법률은 폐지한다.
종전의 규정은 폐지한다.
「전자정부법」에 따른 「정보화위원회」는 폐지한다.
";
    let cross = parse_addendum_cross_statute_amendments(&doc, body, default_eff);
    let targets: Vec<&str> = cross.iter().map(|c| c.target_statute.as_str()).collect();
    assert_eq!(
        targets,
        vec![
            "전자정부법",
            "종전의 주민등록법",
            "행정절차법",
            "구 정보통신망법",
            "구 전자정부법",
            "구 주민등록법",
            "구 서울특별시 조례",
            "구 부산광역시 조례",
            "자본시장과 금융투자업에 관한 법률",
        ],
        "unexpected abolition statute list: {cross:?}"
    );
}

#[test]
fn effective_date_resumes_main_clause_after_comma_joined_leading_proviso() {
    let doc = sample_doc();
    let default_eff = CalendarDate::new(2026, 1, 1).unwrap();

    // Positive: single sentence where `다만, …부터 시행하고, 이 법은 …부터 시행한다.` joins
    // proviso and main clause with a comma rather than a period.
    let comma_joined = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 다만, 제5조는 2027년 1월 1일부터 시행하고, 이 법은 2026년 9월 1일부터 시행한다.
제2조(다른 법률의 개정) ① 전자정부법 일부를 다음과 같이 개정한다.
제10조제2항 중 \"종전\"을 \"통합\"으로 한다.
";
    let cross = parse_addendum_cross_statute_amendments(&doc, comma_joined, default_eff);
    assert_eq!(cross.len(), 1);
    assert_eq!(
        cross[0].effective_date,
        CalendarDate::new(2026, 9, 1).unwrap(),
        "comma-joined main effective date after leading 다만 was lost"
    );

    // Negative control: two comma-joined proviso clauses without `이 법은 …` must still be skipped.
    let multi_proviso_only = "\
개인정보 보호법 일부를 다음과 같이 개정한다.
부칙
제1조(시행일) 다만, 제5조는 2027년 1월 1일부터 시행하고, 제6조는 2027년 3월 1일부터 시행한다. 이 법은 2026년 11월 1일부터 시행한다.
제2조(다른 법률의 개정) ① 전자정부법 일부를 다음과 같이 개정한다.
제10조제2항 중 \"종전\"을 \"통합\"으로 한다.
";
    let cross_neg =
        parse_addendum_cross_statute_amendments(&doc, multi_proviso_only, default_eff);
    assert_eq!(
        cross_neg[0].effective_date,
        CalendarDate::new(2026, 11, 1).unwrap()
    );
}

#[test]
fn bin_path_profile_dir_lookup_ignores_ancestor_decoy() {
    let ws = std::env::temp_dir().join(format!("klaw_bills_binpath_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&ws);
    let deps = ws.join("target/debug/deps");
    std::fs::create_dir_all(&deps).unwrap();
    let fake_exe = deps.join(format!("integration-{}", std::process::id()));
    std::fs::write(&fake_exe, b"").unwrap();
    let file = format!("klaw-bills{}", std::env::consts::EXE_SUFFIX);

    // 음성 대조: 프로필 디렉터리(target/debug)에 실제 바이너리가 없고 조상 디렉터리(target)에
    // 동명 decoy 파일이 있어도 후보로 채택하지 않는다(상위 조상 탐색 금지).
    let decoy = ws.join("target").join(&file);
    std::fs::write(&decoy, b"decoy").unwrap();
    assert_eq!(
        find_bin_in_profile_dir(&fake_exe, &file),
        None,
        "ancestor decoy must not be selected: {}",
        decoy.display()
    );

    // 양성 대조: 프로필 디렉터리에 실제 바이너리가 있으면 그 경로를 선택한다.
    let real = ws.join("target/debug").join(&file);
    std::fs::write(&real, b"bin").unwrap();
    assert_eq!(
        find_bin_in_profile_dir(&fake_exe, &file),
        Some(real.clone())
    );

    // cargo 가 target/debug/build/<pkg>/<hash>/out/ 에 시험 바이너리를 두는 경우에도 같다:
    // 프로필 디렉터리(target/debug)만 보고 조상(target)의 decoy 는 보지 않는다.
    let out = ws.join("target/debug/build/klaw-bills/abc/out");
    std::fs::create_dir_all(&out).unwrap();
    let fake_exe2 = out.join(format!("integration-{}", std::process::id()));
    std::fs::write(&fake_exe2, b"").unwrap();
    std::fs::remove_file(&real).unwrap();
    assert_eq!(find_bin_in_profile_dir(&fake_exe2, &file), None);
    std::fs::write(&real, b"bin").unwrap();
    assert_eq!(find_bin_in_profile_dir(&fake_exe2, &file), Some(real));

    let _ = std::fs::remove_dir_all(&ws);
}
