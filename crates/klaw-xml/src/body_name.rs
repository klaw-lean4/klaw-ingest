//! 스냅샷 본문 XML 파일명 규칙의 단일 정의.
//!
//! 수집기(klaw-fetch)가 본문을 쓰는 이름과 감사기(klaw-audit)가 catalog
//! serial 에서 기대하는 이름은 반드시 같아야 한다. 예전에는 두 크레이트가
//! 같은 함수를 각자 복사해 들고 있어, 한쪽만 바뀌면 감사기가 수집기가 쓴
//! 파일을 비표준 명명으로 오판하거나 그 반대가 될 수 있었다. 두 크레이트가
//! 모두 의존하는 이 크레이트에 정의를 하나만 두고 양쪽이 가져다 쓴다.

use sha2::{Digest, Sha256};

/// serial 에 대응하는 본문 파일명을 돌려준다.
///
/// lstrm 처럼 쉼표로 이어진 법령용어ID 집합이 serial 인 경우 파일명이
/// 파일시스템 상한(255바이트)을 넘어 본문을 쓸 수 없다. 그런 serial 은
/// 결정적 해시 파일명(`long-sha256-<hex>.xml`)으로 저장한다. 원 serial 은
/// catalog·manifest 에 그대로 남으므로 침묵 누락이 아니다. 해시 파일명
/// 모양의 짧은 serial 도 해시해 단사성을 유지하고, 임시 파일 접미사
/// 자리를 남기도록 임계값은 200바이트로 둔다.
pub fn body_file_name(serial: &str) -> String {
    let looks_hashed = serial
        .strip_prefix("long-sha256-")
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()));
    if serial.len() <= 200 && !looks_hashed {
        return format!("{serial}.xml");
    }
    let digest = Sha256::digest(serial.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("long-sha256-{hex}.xml")
}

#[cfg(test)]
mod tests {
    use super::body_file_name;
    use sha2::{Digest, Sha256};

    /// 기대 다이제스트를 피검증 함수 없이 독립 계산한다(자기참조 금지).
    fn sha256_hex_indep(s: &str) -> String {
        Sha256::digest(s.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// INV-10 양성: 짧은 serial 과 200바이트 경계는 평문 파일명을 유지한다.
    /// 음성: 201바이트부터는 평문이 아니라 해시 파일명이다.
    #[test]
    fn inv10_threshold_boundary_200_plain_201_hashed() {
        assert_eq!(body_file_name("253527"), "253527.xml");
        assert_eq!(
            body_file_name(&"1".repeat(200)),
            format!("{}.xml", "1".repeat(200))
        );
        let long = "1".repeat(201);
        assert_eq!(
            body_file_name(&long),
            format!("long-sha256-{}.xml", sha256_hex_indep(&long))
        );
        assert_ne!(body_file_name(&long), format!("{long}.xml"));
    }

    /// INV-10 양성: 해시 파일명 모양(소문자·대문자 64자리 16진수) serial 은
    /// 단사성을 위해 다시 해시한다. 음성: 16진수가 아니거나 길이가 다르면
    /// 해시 모양이 아니므로 평문 통과다.
    #[test]
    fn inv10_hashed_shape_rehashed_nonhex_plain() {
        for suffix in ["a".repeat(64), "A".repeat(64), "0123456789abcdef".repeat(4)] {
            let fake = format!("long-sha256-{suffix}");
            assert_eq!(
                body_file_name(&fake),
                format!("long-sha256-{}.xml", sha256_hex_indep(&fake)),
                "{fake}"
            );
        }
        let nonhex = format!("long-sha256-{}", "g".repeat(64));
        assert_eq!(body_file_name(&nonhex), format!("{nonhex}.xml"));
        let short_hex = format!("long-sha256-{}", "a".repeat(63));
        assert_eq!(body_file_name(&short_hex), format!("{short_hex}.xml"));
        let long_hex = format!("long-sha256-{}", "a".repeat(65));
        assert_eq!(body_file_name(&long_hex), format!("{long_hex}.xml"));
        assert_eq!(
            body_file_name("long-sha256-notahexdigest"),
            "long-sha256-notahexdigest.xml"
        );
    }

    /// INV-10 양성: 서로 다른 긴 serial 은 내용 의존 다이제스트로 갈린다.
    /// 음성: 같은 serial 은 언제나 같은 이름이다(결정론, INV-06).
    #[test]
    fn inv10_digest_is_content_dependent_and_deterministic() {
        let s1 = vec!["5413257"; 60].join(",");
        let s2 = vec!["5413258"; 60].join(",");
        assert_eq!(
            body_file_name(&s1),
            format!("long-sha256-{}.xml", sha256_hex_indep(&s1))
        );
        assert_ne!(body_file_name(&s1), body_file_name(&s2));
        assert_eq!(body_file_name(&s1), body_file_name(&s1));
        assert!(body_file_name(&s1).len() <= 240);
    }
}
