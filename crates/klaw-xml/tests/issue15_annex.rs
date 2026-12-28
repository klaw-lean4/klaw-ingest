//! 이슈 #15 (`#842` context·annex 계약) 재현 시험.
//! `annex_known` 소실로 별표 인용 검사가 통째로 빠지고, 버려진 별표 단위가
//! `annex_unsure` 없이 사라져 없는 별표가 A등급으로 단정되는 경계를 고정한다.

use std::path::PathBuf;

fn law_xml(annex: &str) -> String {
    format!(
        "<법령><기본정보><법령ID>15</법령ID><법령명_한글>시험법</법령명_한글><법종구분>법률</법종구분><시행일자>20260101</시행일자></기본정보>\
         <조문><조문단위><조문번호>1</조문번호><조문여부>조문</조문여부><조문제목>목적</조문제목>\
         <조문내용>제1조(목적) 기준은 별표 1과 같다.</조문내용></조문단위></조문>{annex}</법령>"
    )
}

fn unit(kind: &str, no: &str, branch: &str) -> String {
    format!(
        "<별표단위><별표구분>{kind}</별표구분><별표번호>{no}</별표번호><별표가지번호>{branch}</별표가지번호>\
         <별표제목>기준표</별표제목><별표내용>기준을 준수하여야 한다.</별표내용></별표단위>"
    )
}

fn parse_law(annex: &str) -> klaw_xml::Law {
    klaw_xml::parse_law_bytes("15.xml", law_xml(annex).as_bytes(), false, None, false).unwrap()
}

fn parse_doc(tag: &str, kind: &str, xml: &str) -> klaw_xml::Law {
    let dir: PathBuf =
        std::env::temp_dir().join(format!("klaw-xml-15-annex-{}-{}", tag, std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("{kind}.xml"));
    std::fs::write(&p, xml).unwrap();
    let law = klaw_xml::kdocs::parse_doc_xml(p.to_str().unwrap(), kind)
        .unwrap()
        .expect("문서가 파싱돼야 한다");
    let _ = std::fs::remove_dir_all(&dir);
    law
}

// ---------------------------------------------------------------- 양성 대조

#[test]
fn nested_annex_wrapper_still_marks_annex_known() {
    // 별표 래퍼가 직계 자식이 아니어도 별표단위는 자손에서 수집된다.
    // 수집된 목록이 있는데 annex_known=false 면 소비자 별표 인용 검사가 통째로 빠진다.
    let law = parse_law(&format!(
        "<부록><별표>{}</별표></부록>",
        unit("별표", "0001", "00")
    ));
    assert_eq!(law.annexes.len(), 1);
    assert!(law.annex_known, "중첩 래퍼의 별표 목록도 알려진 목록이다");
    assert!(!law.annex_unsure);
}

#[test]
fn annex_units_without_wrapper_mark_annex_known() {
    let law = parse_law(&unit("별표", "0001", "00"));
    assert_eq!(law.annexes.len(), 1);
    assert!(law.annex_known);
    assert!(!law.annex_unsure);
}

#[test]
fn direct_wrapper_annex_stays_known_and_sure() {
    let law = parse_law(&format!("<별표>{}</별표>", unit("서식", "0002", "01")));
    assert!(law.annex_known);
    assert!(!law.annex_unsure);
    assert_eq!(law.annexes.len(), 1);
    assert_eq!(law.annexes[0].kind, 2);
}

#[test]
fn annex_doc_populates_inventory_and_known() {
    let xml = format!(
        "<법령><기본정보><법령ID>606</법령ID><법령명_한글>테스트법 시행규칙</법령명_한글><법종구분>부령</법종구분><시행일자>20230101</시행일자></기본정보><별표>{}</별표></법령>",
        unit("별표", "0001", "00")
    );
    let law = parse_doc("licbyl-ok", "licbyl", &xml);
    assert!(law.annex_known, "별표 문서 자체가 별표 목록을 안다");
    assert!(!law.annex_unsure);
    assert_eq!(law.annexes.len(), 1);
    assert_eq!(law.annexes[0].kind, 1);
}

#[test]
fn case_doc_annex_citations_are_scannable_but_unsure() {
    // 사건 문서는 자기 별표 목록이 없지만 본문 별표 인용 검사는 돌아야 한다.
    // 목록을 모르므로 A등급 단정은 막도록 unsure 로 표시한다.
    let xml = "<PrecService><판례정보일련번호>202</판례정보일련번호><사건번호>2021다1234</사건번호><선고일자>20220501</선고일자>\
               <판결요지>별표 1의 기준을 적용하여야 합니다.</판결요지><판례내용>【주 문】\n상고를 기각한다.</판례내용></PrecService>";
    let law = parse_doc("prec", "prec", xml);
    assert!(
        law.annex_known,
        "사건 문서 별표 인용 검사가 빠져서는 안 된다"
    );
    assert!(law.annex_unsure, "자기 목록이 없으므로 A등급 단정 금지");
}

// ---------------------------------------------------------------- 음성 대조

#[test]
fn unknown_annex_kind_marks_unsure_not_silent_drop() {
    // 구분이 별표·별지·서식 밖이면 단위가 버려진다. unsure 없이 버리면
    // 본문의 별표 1 인용이 목록에 없는 것으로 A등급 단정된다.
    let law = parse_law(&format!("<별표>{}</별표>", unit("부록", "0001", "00")));
    assert!(law.annex_known);
    assert!(
        law.annex_unsure,
        "버려진 별표 단위는 unsure 로 전달돼야 한다"
    );
}

#[test]
fn non_numeric_annex_number_marks_unsure() {
    let law = parse_law(&format!("<별표>{}</별표>", unit("별표", "가", "00")));
    assert!(law.annex_known);
    assert!(
        law.annex_unsure,
        "숫자 아닌 별표번호는 코드 0으로 접어 단정하면 안 된다"
    );
    assert!(
        law.annexes.is_empty(),
        "코드 0 별표가 목록에 들어가면 안 된다"
    );
}

#[test]
fn non_numeric_annex_branch_marks_unsure() {
    let law = parse_law(&format!("<별표>{}</별표>", unit("별표", "0001", "가")));
    assert!(law.annex_unsure);
}

#[test]
fn annex_doc_unknown_kind_marks_unsure() {
    let xml = format!(
        "<법령><기본정보><법령ID>607</법령ID><법령명_한글>테스트법 시행규칙</법령명_한글><법종구분>부령</법종구분><시행일자>20230101</시행일자></기본정보><별표>{}</별표></법령>",
        unit("부록", "0001", "00")
    );
    let law = parse_doc("licbyl-bad", "licbyl", &xml);
    assert!(law.annex_known);
    assert!(law.annex_unsure);
}

#[test]
fn law_without_annex_wrapper_stays_unknown() {
    // 별표 래퍼도 단위도 없으면 목록 자체를 모른다. 알려진 빈 목록으로 단정하지 않는다.
    let law = parse_law("");
    assert!(!law.annex_known);
    assert!(law.annexes.is_empty());
}

#[test]
fn annex_branch_1000_and_zero_number_mark_unsure() {
    // 가지번호 1000은 별표 2의 코드와 겹치고, 번호 0은 인용 코드가 아니다.
    for (no, branch) in [("0001", "1000"), ("", "00")] {
        let law = parse_law(&format!("<별표>{}</별표>", unit("별표", no, branch)));
        assert!(law.annex_known, "{no}/{branch}");
        assert!(law.annex_unsure, "{no}/{branch}");
        assert!(law.annexes.is_empty(), "{no}/{branch}");
    }
}

#[test]
fn empty_annex_wrapper_is_known_empty_list() {
    // 래퍼가 비어 있으면 별표가 없다는 것을 안다. 모르는 것과 구분된다.
    let law = parse_law("<별표></별표>");
    assert!(law.annex_known);
    assert!(!law.annex_unsure);
    assert!(law.annexes.is_empty());
}

#[test]
fn ordin_title_rescues_unclassified_unit() {
    // 자치법규는 제목에서 종류·번호를 확정할 수 있으면 필드 구분이 비어도 목록에 싣는다.
    let xml = "<법령><자치법규기본정보><자치법규ID>900002</자치법규ID><자치법규명>시험조례</자치법규명><시행일자>20250101</시행일자></자치법규기본정보>\
               <별표><별표단위><별표구분></별표구분><별표번호></별표번호><별표가지번호></별표가지번호>\
               <별표제목>별표 1 기준</별표제목><별표내용>기준을 준수하여야 한다.</별표내용></별표단위></별표></법령>";
    let law = klaw_xml::parse_law_bytes("900002.xml", xml.as_bytes(), false, None, false).unwrap();
    assert!(law.annex_known);
    assert!(!law.annex_unsure);
    assert_eq!(law.annexes.len(), 1);
    assert_eq!(law.annexes[0].kind, 1);
}

#[test]
fn annex_doc_non_numeric_number_marks_unsure() {
    let xml = format!(
        "<법령><기본정보><법령ID>608</법령ID><법령명_한글>테스트법 시행규칙</법령명_한글><법종구분>부령</법종구분><시행일자>20230101</시행일자></기본정보><별표>{}</별표></법령>",
        unit("별표", "가", "00")
    );
    let law = parse_doc("licbyl-nonnumeric", "licbyl", &xml);
    assert!(law.annex_known);
    assert!(law.annex_unsure);
    assert!(law.annexes.is_empty());
}

#[test]
fn single_unnumbered_annex_0000_is_preserved_not_unsure() {
    // 법제처 표준: 단일 무번호 [별표]는 별표번호 0000/가지 00으로 기록된다.
    // 버리면 과징금·과태료 별표 본문이 하위 테이블 검증에서 소실된다.
    let xml = format!(
        "<별표>{}</별표>",
        "<별표단위><별표구분>별표</별표구분><별표번호>0000</별표번호><별표가지번호>00</별표가지번호>\
         <별표제목>[별표] 과징금의 부과기준(제12조제1항 관련)</별표제목>\
         <별표내용>과징금 기준을 준수하여야 한다.</별표내용></별표단위>"
    );
    let law = parse_law(&xml);
    assert!(law.annex_known);
    assert!(!law.annex_unsure, "표준 단일 무번호 별표는 unsure가 아니다");
    assert_eq!(law.annexes.len(), 1);
    assert_eq!(law.annexes[0].kind, 1);
    assert!(law.annexes[0].title.contains("과징금"));
}

#[test]
fn unnumbered_annex_with_positive_branch_or_numbered_title_is_unsure() {
    for (branch, title) in [("01", "[별표] 기준"), ("00", "별표 1 기준")] {
        let xml = format!(
            "<별표><별표단위><별표구분>별표</별표구분><별표번호>0000</별표번호><별표가지번호>{branch}</별표가지번호>\
             <별표제목>{title}</별표제목><별표내용>기준을 준수하여야 한다.</별표내용></별표단위></별표>"
        );
        let law = parse_law(&xml);
        assert!(law.annex_unsure, "{branch}/{title}");
        assert!(law.annexes.is_empty(), "{branch}/{title}");
    }
}

#[test]
fn ordinbyl_title_kind_and_range_are_restored() {
    // 자치법규 별표 문서는 구분 칸이 서식이어도 제목 [별표 1]이 정본이고,
    // 한 단위가 범위(별지 제1~11호 서식)를 담을 수 있다.
    let xml = "<LawService><자치법규기본정보><자치법규ID>20</자치법규ID><자치법규명>시험조례</자치법규명><자치법규종류>조례</자치법규종류><시행일자>20240101</시행일자><지자체기관명>시험시</지자체기관명></자치법규기본정보>\
               <별표><별표단위><별표구분>서식</별표구분><별표번호>0001</별표번호><별표가지번호>00</별표가지번호>\
               <별표제목>[별표 1] 입장료 감경</별표제목><별표내용>감경 기준을 준수하여야 한다.</별표내용></별표단위>\
               <별표단위><별표구분>서식</별표구분><별표번호>0002</별표번호><별표가지번호>00</별표가지번호>\
               <별표제목>별지 제1~3호 서식</별표제목><별표내용>신청서를 제출하여야 한다.</별표내용></별표단위></별표></LawService>";
    let law = parse_doc("ordinbyl-title", "ordinbyl", xml);
    assert!(law.annex_known);
    assert!(!law.annex_unsure);
    let kinds: Vec<i64> = law.annexes.iter().map(|a| a.kind).collect();
    assert_eq!(kinds, vec![1, 2, 2, 2], "별표 1 + 별지 1~3호");
}

#[test]
fn ordinbyl_bare_title_marks_unsure() {
    let xml = "<LawService><자치법규기본정보><자치법규ID>21</자치법규ID><자치법규명>시험조례</자치법규명><자치법규종류>조례</자치법규종류><시행일자>20240101</시행일자><지자체기관명>시험시</지자체기관명></자치법규기본정보>\
               <별표><별표단위><별표구분>별표</별표구분><별표번호>0001</별표번호><별표가지번호>00</별표가지번호>\
               <별표제목>[별표] 이용지원 대상자 및 할인기준</별표제목><별표내용>기준을 준수하여야 한다.</별표내용></별표단위></별표></LawService>";
    let law = parse_doc("ordinbyl-bare", "ordinbyl", xml);
    assert!(law.annex_known);
    assert!(law.annex_unsure, "무번호 자치법규 별표 제목은 unsure");
}

#[test]
fn annex_wrapper_with_text_but_no_units_marks_unsure() {
    let law = parse_law("<별표><별표내용>별표 1 기준표</별표내용></별표>");
    assert!(law.annex_known);
    assert!(law.annex_unsure);
    assert!(law.annexes.is_empty());
}

#[test]
fn annex_doc_unnumbered_0000_is_preserved() {
    let xml = format!(
        "<법령><기본정보><법령ID>609</법령ID><법령명_한글>테스트법 시행령</법령명_한글><법종구분>대통령령</법종구분><시행일자>20230101</시행일자></기본정보><별표>{}</별표></법령>",
        "<별표단위><별표구분>별표</별표구분><별표번호>0000</별표번호><별표가지번호>00</별표가지번호>\
         <별표제목>[별표] 과태료의 부과기준</별표제목><별표내용>과태료 기준을 준수하여야 한다.</별표내용></별표단위>"
    );
    let law = parse_doc("licbyl-unnumbered", "licbyl", &xml);
    assert!(law.annex_known);
    assert!(!law.annex_unsure);
    assert_eq!(law.annexes.len(), 1);
}

#[test]
fn whitespace_or_comment_only_annex_wrapper_is_known_empty() {
    for annex in ["<별표>\n  </별표>", "<별표><!--x--></별표>"] {
        let law = parse_law(annex);
        assert!(law.annex_known, "{annex}");
        assert!(!law.annex_unsure, "{annex}");
        assert!(law.annexes.is_empty(), "{annex}");
    }
}

#[test]
fn annex_title_cross_reference_in_related_paren_is_not_own_number() {
    // 후미 (... 관련) 괄호 안 서식 교차참조는 이 별표의 번호가 아니다.
    assert!(klaw_xml::parse_annex_title("수수료의 기준(제10조 및 별지 제1호서식 관련)").is_empty());
    // 선두 헤더가 있으면 후미 관련 괄호를 떼고도 헤더 번호는 남는다.
    assert_eq!(
        klaw_xml::parse_annex_title("[별표 1] 수수료의 기준(제10조 및 별지 제2호서식 관련)").len(),
        1
    );
    // 단일 무번호 별표가 교차참조 제목 때문에 버려지면 안 된다.
    let xml = "<별표><별표단위><별표구분>별표</별표구분><별표번호>0000</별표번호><별표가지번호>00</별표가지번호>\
               <별표제목>수수료의 기준(제10조 및 별지 제1호서식 관련)</별표제목>\
               <별표내용>수수료 기준을 준수하여야 한다.</별표내용></별표단위></별표>";
    let law = parse_law(xml);
    assert!(!law.annex_unsure);
    assert_eq!(law.annexes.len(), 1);
    assert_eq!(law.annexes[0].kind, 1);
}

#[test]
fn ordinbyl_cross_reference_title_does_not_steal_form_number() {
    let xml = "<LawService><자치법규기본정보><자치법규ID>22</자치법규ID><자치법규명>시험조례</자치법규명><자치법규종류>조례</자치법규종류><시행일자>20240101</시행일자><지자체기관명>시험시</지자체기관명></자치법규기본정보>\
               <별표><별표단위><별표구분>별표</별표구분><별표번호>0001</별표번호><별표가지번호>00</별표가지번호>\
               <별표제목>수수료의 기준(제10조 및 별지 제2호서식 관련)</별표제목><별표내용>기준을 준수하여야 한다.</별표내용></별표단위></별표></LawService>";
    let law = parse_doc("ordinbyl-crossref", "ordinbyl", xml);
    assert!(law.annex_known);
    assert!(law.annex_unsure, "제목에서 번호를 확정 못하면 unsure");
    assert_eq!(law.annexes.len(), 1);
    assert_eq!(law.annexes[0].kind, 1, "별지 제2호서식으로 확정하면 안 된다");
}

#[test]
fn annex_title_related_paren_boundaries() {
    // 후행 개정연혁 태그 뒤의 관련 괄호도 절단한다.
    assert!(klaw_xml::parse_annex_title("수수료의 기준(제10조 및 별지 제1호서식 관련) <개정 2024. 1. 1.>").is_empty());
    assert!(klaw_xml::parse_annex_title("수수료의 기준(제10조 및 별지 제1호서식 관련) [전문개정 2024. 1. 1.]").is_empty());
    // 중첩 괄호는 균형 잡힌 바깥 여는 괄호에서 절단한다.
    assert!(klaw_xml::parse_annex_title("수수료의 기준(제10조 및 별지 제1호서식(갑) 관련)").is_empty());
    assert!(klaw_xml::parse_annex_title("수수료의 기준(별지 제1호서식 및 제10조(단서) 관련)").is_empty());
    // 선두 대괄호 헤더 자체는 관련 문구가 있어도 지우지 않는다.
    assert_eq!(klaw_xml::parse_annex_title("[별표 1 - 제3조 관련]").len(), 1);
    // 선두 헤더 + 후미 관련 괄호 + 개정 태그.
    assert_eq!(
        klaw_xml::parse_annex_title("[별표 1] 수수료의 기준(제10조 및 별지 제2호서식 관련) <개정 2024. 1. 1.>").len(),
        1
    );
}

#[test]
fn annex_title_bracket_kind_boundaries() {
    // 음성: 관련 부기 안 부등호가 소괄호 균형을 깨면 안 된다 (BLK-1a).
    assert!(klaw_xml::parse_annex_title("수수료의 기준(온도 > 30℃, 제10조 및 별지 제1호서식 관련)").is_empty());
    assert!(klaw_xml::parse_annex_title("수수료의 기준(별지 제1호서식, pH < 5 관련)").is_empty());
    // 음성: 거북등괄호 부기·개정 태그도 절단한다 (BLK-1b).
    assert!(klaw_xml::parse_annex_title("수수료의 기준〔제10조 및 별지 제1호서식 관련〕").is_empty());
    assert!(klaw_xml::parse_annex_title("수수료의 기준(제10조 및 별지 제1호서식 관련) 〔개정 2024. 1. 1.〕").is_empty());
    // 양성: 선행 공백이 있어도 선두 헤더는 남는다 (BLK-1c).
    assert_eq!(klaw_xml::parse_annex_title(" [별표 1 - 제3조 관련]").len(), 1);
    assert_eq!(klaw_xml::parse_annex_title(" [별표 1 <개정 2024. 1. 1.>]").len(), 1);
    assert_eq!(klaw_xml::parse_annex_title("\n[별표 1] 수수료의 기준").len(), 1);
    // 양성/음성 쌍: 외곽 대괄호가 헤더+관련 부기를 감싸면 부기 안
    // 교차참조만 버리고 헤더 번호는 남긴다 (합당 NB-1).
    let outer = klaw_xml::parse_annex_title("[별표 1(제3조 및 별지 제2호서식 관련)]");
    assert_eq!(outer.len(), 1, "{outer:?}");
    assert_eq!(outer[0].0, 1);
    // 부기 없는 외곽 헤더는 그대로 보존한다.
    assert_eq!(klaw_xml::parse_annex_title("[별표 1 수수료의 기준]").len(), 1);
    assert_eq!(klaw_xml::parse_annex_title("[별표 1(수수료 기준)]").len(), 1);
    // 음성: 이중 외곽 괄호도 재귀적으로 벗겨 부기 안 교차참조를 버린다.
    for title in [
        "[[별표 1(별지 제2호서식 관련)]]",
        "〔[별표 1(별지 제2호서식 관련)]〕",
        "[[[별표 1(별지 제2호서식 관련)]]]",
    ] {
        let parsed = klaw_xml::parse_annex_title(title);
        assert_eq!(parsed.len(), 1, "{title}: {parsed:?}");
        assert_eq!(parsed[0].0, 1, "{title}: {parsed:?}");
    }
    assert!(klaw_xml::parse_annex_title("[[수수료 기준(별지 제2호서식 관련)]]").is_empty());
    // 양성: 부기 없는 이중 외곽 선두 헤더는 보존한다 (INV-10 대조).
    for title in [
        "[[별표 1 - 제3조 관련]]",
        "〔[별표 1 - 제3조 관련]〕",
        "[[별표 1 수수료의 기준]]",
    ] {
        let parsed = klaw_xml::parse_annex_title(title);
        assert_eq!(parsed.len(), 1, "{title}: {parsed:?}");
        assert_eq!(parsed[0].0, 1, "{title}: {parsed:?}");
    }

    // 음성: 관련 부기 뒤에 제목 접미가 붙어도 교차참조를 버린다 (합당 NB-1).
    for title in [
        "[별표 1(별지 제2호서식 관련)] 수수료 기준",
        "[[별표 1(별지 제2호서식 관련) 수수료 기준]]",
        "별표 1(별지 제2호서식 관련) 수수료 기준",
        "별표 1 <개정 2024. 1. 1.> 수수료 기준",
    ] {
        let parsed = klaw_xml::parse_annex_title(title);
        assert_eq!(parsed.len(), 1, "{title}: {parsed:?}");
        assert_eq!(parsed[0].0, 1, "{title}: {parsed:?}");
    }
    // 양성: 접미 안 실제 별표 번호와 선두 헤더는 보존한다 (INV-10 대조).
    let both = klaw_xml::parse_annex_title("[별표 1] 및 별표 2 수수료 기준");
    assert_eq!(both.len(), 2, "{both:?}");
    let both = klaw_xml::parse_annex_title("별표 1(수수료 기준) 및 별표 2");
    assert_eq!(both.len(), 2, "{both:?}");
    let kept = klaw_xml::parse_annex_title("[별표 1 - 제3조 관련] 수수료 기준");
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].0, 1, "{kept:?}");

    // 양성: 제목 뒤 비선두 헤더 구간(대시 구분·중첩 부기)도 보존한다 (합당 NB-1).
    let kept = klaw_xml::parse_annex_title("수수료의 기준[별표 1 - 제3조 관련]");
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].0, 1, "{kept:?}");
    let kept = klaw_xml::parse_annex_title("수수료의 기준[별표 1(별지 제2호서식 관련)]");
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].0, 1, "{kept:?}");
    // 음성: 같은 자리의 순수 관련 부기는 교차참조 번호를 버린다 (합당 NB-1).
    assert!(klaw_xml::parse_annex_title("수수료의 기준[별지 제2호서식 관련]").is_empty());

    // 음성: 선두 관련 괄호도 헤더 판정을 통과할 때만 보존한다 (합당 NB-2).
    // 대시 뒤가 다른 별표·별지·서식 교차참조면 헤더가 아니라 부기다.
    for title in [
        "(별지 제2호서식 관련)",
        "[별지 제2호서식 관련]",
        "(제10조 및 별지 제2호서식 관련)",
        "(별표 2 관련)",
        "수수료의 기준(별표 1 - 별지 제2호서식 관련)",
        "(별표 1 - 별지 제2호서식 관련)",
        "수수료의 기준(별지 제2호서식 - 관련)",
        "(별지 제2호서식 - 관련)",
    ] {
        let parsed = klaw_xml::parse_annex_title(title);
        assert!(parsed.is_empty(), "{title}: {parsed:?}");
    }
}
