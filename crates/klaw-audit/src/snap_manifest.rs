//! 스냅샷 원문 디렉터리의 결정적 SHA-256 봉인 매니페스트(`snap_manifest.sha256`) 생성·검증 (#22).
//!
//! 형식:
//! ```text
//! # schema=1 root=<64-hex> count=<N>
//! <64-hex-sha256>  <size-bytes>  <rel-path-posix>
//! ```
//!
//! - 빈 스냅샷(`count == 0`)은 봉인·검증 모두 오류로 거부한다 (`INV-03`).
//! - 심볼릭 링크·특수 파일·비UTF-8 파일명은 예약명·제외 경로 여부를 불문하고 침묵 제외 없이 즉시 오류로 거부한다 (`INV-05`).
//! - 스냅샷 내부 매니페스트 파일 자신(실제 활성 `out_path`/`manifest_path` 정규 파일 1건)만 자기 포함을 방지하며, 외부·커스텀 매니페스트 사용 시 스냅샷 루트에 남은 예약명(`snap_manifest.sha256`)이나 원자적 스테이징 임시 파일(`.snap_manifest.sha256.tmp`, `.snap_manifest.sha256.tmp.*`, 활성 `.<manifest>.tmp` / `.<manifest>.tmp.*`, `.<name>.tmp.<pid>.<seq>`) 잔재·경합·출력 경로 충돌은 봉인·검증 모두 즉시 오류로 거부한다 (`INV-05`, `INV-07`).
//! - 봉인 대상은 정규 파일 엔트리이며, 파일이 없는 하위 빈 디렉터리는 별도 행으로 기록하지 않는다(전체 정규 파일 `0`건이면 `INV-03`으로 거부).
//! - 경로는 POSIX 구분자(`/`) 기준 사전순으로 정렬해 플랫폼 독립 결정론을 보장한다 (`INV-06`).
//! - 고유 임시 파일 작성 후 `sync_all` + `rename`(+ 부모 디렉터리 sync)으로 원자적으로 교체한다 (`INV-07`).

use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub const DEFAULT_MANIFEST_NAME: &str = "snap_manifest.sha256";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestEntry {
    pub rel_path: String,
    pub size: u64,
    pub sha256: String,
}

fn next_tmp_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

fn sha256_file(path: &Path) -> io::Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hex_lower(&hasher.finalize())))
}

/// 경로를 절대 경로로 만든 뒤, 디스크에 실제로 존재하는 가장 긴 조상 접두사만 `canonicalize`하고
/// 아직 생성되지 않은 나머지 꼬리(`.` 제거)를 이어 붙인다.
/// `snap_dir`이 심볼릭 링크(`/snap/current`)이고 `manifest_path`가 아직 생성 전인 하위 디렉터리를 가리켜도
/// `strip_prefix`가 정확히 동작하게 하며, 미생성 중간 디렉터리(또는 비디렉터리 파일)를 거치는 `..` 경로는
/// 유령 디렉터리 생성·자기 포함(`exclude_rel` 불일치)·봉인/검증 비대칭을 막기 위해 명시적으로 거부한다 (`INV-06`, `INV-07`).
fn canonicalize_preserving_missing_tail(path: &Path) -> io::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let comps: Vec<std::path::Component<'_>> = abs.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        if matches!(comp, std::path::Component::ParentDir) {
            let mut ancestor = PathBuf::new();
            for c in &comps[..idx] {
                ancestor.push(c.as_os_str());
            }
            if !ancestor.as_os_str().is_empty()
                && !fs::metadata(&ancestor).is_ok_and(|m| m.is_dir())
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "manifest path cannot traverse '..' through non-existent or non-directory ancestor (INV-07): {}",
                        path.display()
                    ),
                ));
            }
        }
    }
    for split in (1..=comps.len()).rev() {
        let mut prefix = PathBuf::new();
        for c in &comps[..split] {
            prefix.push(c.as_os_str());
        }
        if let Ok(mut canon) = fs::canonicalize(&prefix) {
            if split < comps.len() && !canon.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "manifest path traverses non-directory ancestor (INV-07): {}",
                        path.display()
                    ),
                ));
            }
            for c in &comps[split..] {
                match c {
                    std::path::Component::CurDir => {}
                    std::path::Component::ParentDir => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "manifest path cannot traverse '..' through non-existent intermediate directory (INV-07): {}",
                                path.display()
                            ),
                        ));
                    }
                    std::path::Component::Normal(name) => canon.push(name),
                    other => canon.push(other.as_os_str()),
                }
            }
            return Ok(canon);
        }
    }
    Ok(abs)
}

/// 매니페스트 출력 경로가 `snap_dir` 내부를 가리키면 그 POSIX 상대 경로를 계산해 자기 포함을 막는다.
fn resolve_manifest_rel_inside_snap(
    snap_dir: &Path,
    manifest_path: &Path,
) -> io::Result<Option<String>> {
    let mf_abs = canonicalize_preserving_missing_tail(manifest_path)?;
    if manifest_path.file_name().is_none() && mf_abs.file_name().is_none() {
        return Ok(None);
    }
    let snap_canon = fs::canonicalize(snap_dir).unwrap_or_else(|_| snap_dir.to_path_buf());
    let Ok(rel) = mf_abs.strip_prefix(&snap_canon) else {
        return Ok(None);
    };
    let mut parts = Vec::new();
    for comp in rel.components() {
        let Some(s) = comp.as_os_str().to_str() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "non-UTF-8 manifest path inside snapshot is not supported",
            ));
        };
        parts.push(s);
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(parts.join("/")))
    }
}

/// `write_snap_manifest`가 생성하는 원자적 스테이징 임시 파일(`.<name>.tmp.<pid>.<seq>`) 또는
/// 기본/활성 매니페스트의 `.tmp` 잔재 패턴인지 판별한다 (`INV-07`).
fn is_manifest_staging_temp(name_str: &str, rel_prefix: &str, exclude_rel: Option<&str>) -> bool {
    let default_tmp_prefix = format!(".{DEFAULT_MANIFEST_NAME}.tmp");
    if name_str == default_tmp_prefix
        || name_str
            .strip_prefix(&default_tmp_prefix)
            .is_some_and(|rest| rest.starts_with('.'))
    {
        return true;
    }
    if let Some(ex) = exclude_rel {
        let (ex_parent, ex_name) = match ex.rsplit_once('/') {
            Some((p, n)) => (p, n),
            None => ("", ex),
        };
        if rel_prefix == ex_parent {
            let active_tmp_prefix = format!(".{ex_name}.tmp");
            if name_str == active_tmp_prefix
                || name_str
                    .strip_prefix(&active_tmp_prefix)
                    .is_some_and(|rest| rest.starts_with('.'))
            {
                return true;
            }
        }
    }
    // 다른 커스텀 `--out <snap>/<other>` 실행이 남긴 `.<other>.tmp.<pid>.<seq>` 크래시 잔재도 차단한다.
    if let Some(after_dot) = name_str.strip_prefix('.') {
        if let Some((base, pid_seq)) = after_dot.rsplit_once(".tmp.") {
            if !base.is_empty() {
                if let Some((pid, seq)) = pid_seq.split_once('.') {
                    if !pid.is_empty()
                        && !seq.is_empty()
                        && pid.bytes().all(|b| b.is_ascii_digit())
                        && seq.bytes().all(|b| b.is_ascii_digit())
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn collect_entries(
    dir: &Path,
    rel_prefix: &str,
    exclude_rel: Option<&str>,
    out: &mut Vec<ManifestEntry>,
) -> io::Result<()> {
    for ent in fs::read_dir(dir)? {
        let ent = ent?;
        let raw_name = ent.file_name();
        let Some(name_str) = raw_name.to_str() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("non-UTF-8 entry name in snapshot: {}", ent.path().display()),
            ));
        };
        if name_str.contains('\n') || name_str.contains('\r') || name_str.contains('\\') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("disallowed control/backslash char in snapshot entry: {name_str}"),
            ));
        }
        let rel_posix = if rel_prefix.is_empty() {
            name_str.to_string()
        } else {
            format!("{rel_prefix}/{name_str}")
        };
        // 심볼릭 링크 검사는 제외 경로·예약명 분기보다 항상 먼저 수행해 침묵 제외를 원천 차단한다 (INV-05).
        let ft = ent.file_type()?;
        if ft.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("symlink entry is not allowed in sealed snapshot: {rel_posix}"),
            ));
        }
        // 중단 잔재 또는 동시 봉인 스테이징 임시 파일(`.<manifest>.tmp.<pid>.<seq>`)이 일반 항목으로
        // 봉인·오염되는 것을 명시적 오류로 차단한다 (INV-07).
        if is_manifest_staging_temp(name_str, rel_prefix, exclude_rel) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "manifest staging temporary file residue/conflict in snapshot (INV-07): {rel_posix}"
                ),
            ));
        }
        if exclude_rel == Some(rel_posix.as_str()) {
            if !ft.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "manifest path inside snapshot must be a regular file: {rel_posix}"
                    ),
                ));
            }
            continue;
        }
        if rel_posix == DEFAULT_MANIFEST_NAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "unexpected reserved manifest entry in snapshot when using external/custom manifest path (INV-05): {rel_posix}"
                ),
            ));
        }
        let path = ent.path();
        if ft.is_dir() {
            collect_entries(&path, &rel_posix, exclude_rel, out)?;
        } else if ft.is_file() {
            let (size, sha256) = sha256_file(&path)?;
            out.push(ManifestEntry {
                rel_path: rel_posix,
                size,
                sha256,
            });
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("non-regular file entry is not allowed in sealed snapshot: {rel_posix}"),
            ));
        }
    }
    Ok(())
}

pub fn compute_root_hash(entries: &[ManifestEntry]) -> String {
    let mut hasher = Sha256::new();
    for e in entries {
        hasher.update(e.rel_path.as_bytes());
        hasher.update(b"\t");
        hasher.update(e.size.to_string().as_bytes());
        hasher.update(b"\t");
        hasher.update(e.sha256.as_bytes());
        hasher.update(b"\n");
    }
    hex_lower(&hasher.finalize())
}

fn scan_snap_entries_excluding(
    snap_dir: &Path,
    manifest_path: Option<&Path>,
) -> io::Result<Vec<ManifestEntry>> {
    let exclude_rel = match manifest_path {
        Some(mp) => resolve_manifest_rel_inside_snap(snap_dir, mp)?,
        None => None,
    };
    let mut entries = Vec::new();
    collect_entries(snap_dir, "", exclude_rel.as_deref(), &mut entries)?;
    entries.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    if entries.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "snapshot directory contains 0 sealable files (INV-03): {}",
                snap_dir.display()
            ),
        ));
    }
    Ok(entries)
}

/// 스냅샷 디렉터리의 `snap_manifest.sha256`을 원자적으로 생성하고 루트 해시를 반환한다.
pub fn write_snap_manifest(snap_dir: &Path, out_path: &Path) -> io::Result<String> {
    // 대상 경로 자체(스냅샷 내·외부 불문)가 심볼릭 링크이면 덮어쓰거나 따르지 않고 거부한다.
    if let Ok(meta) = fs::symlink_metadata(out_path) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "manifest output path must not be a symlink: {}",
                    out_path.display()
                ),
            ));
        }
    }
    if let Some(rel) = resolve_manifest_rel_inside_snap(snap_dir, out_path)? {
        if rel.contains('\n') || rel.contains('\r') || rel.contains('\\') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("disallowed control/backslash char in manifest path inside snapshot: {rel}"),
            ));
        }
        // 스냅샷 내부 출력 경로(파일명 또는 상위 하위디렉터리) 자체가 스테이징 임시 파일 패턴이나
        // 루트 예약명 디렉터리와 겹치면 봉인은 성공하고 직후 검증이 실패하는 비대칭이 생기므로 사전 거부한다 (INV-05, INV-07).
        let mut comp_prefix = String::new();
        for comp in rel.split('/') {
            if is_manifest_staging_temp(comp, &comp_prefix, Some(rel.as_str())) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "manifest output path inside snapshot collides with staging temporary file pattern (INV-07): {rel}"
                    ),
                ));
            }
            if comp_prefix.is_empty()
                && comp == DEFAULT_MANIFEST_NAME
                && rel != DEFAULT_MANIFEST_NAME
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "manifest output path inside snapshot cannot traverse reserved root manifest name (INV-05): {rel}"
                    ),
                ));
            }
            if !comp_prefix.is_empty() {
                comp_prefix.push('/');
            }
            comp_prefix.push_str(comp);
        }
    } else if out_path.to_str().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "non-UTF-8 manifest output path is not supported",
        ));
    }
    let entries = scan_snap_entries_excluding(snap_dir, Some(out_path))?;
    let root_hash = compute_root_hash(&entries);
    let mut text = format!("# schema=1 root={root_hash} count={}\n", entries.len());
    for e in &entries {
        text.push_str(&format!("{}  {}  {}\n", e.sha256, e.size, e.rel_path));
    }

    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        out_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(DEFAULT_MANIFEST_NAME),
        std::process::id(),
        next_tmp_seq()
    );
    let tmp_path = parent.join(tmp_name);
    let write_res = (|| -> io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp_path, out_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    #[cfg(unix)]
    if let Ok(dir_f) = File::open(parent) {
        let _ = dir_f.sync_all();
    }
    Ok(root_hash)
}

/// 기록된 `snap_manifest.sha256`과 현재 스냅샷 디렉터리 내용을 대조 검증한다.
pub fn verify_snap_manifest(
    snap_dir: &Path,
    manifest_path: &Path,
) -> Result<(String, usize), String> {
    canonicalize_preserving_missing_tail(manifest_path)
        .map_err(|e| format!("invalid manifest path {}: {e}", manifest_path.display()))?;
    let raw = fs::read_to_string(manifest_path)
        .map_err(|e| format!("failed to read manifest {}: {e}", manifest_path.display()))?;
    let mut lines = raw.lines();
    let header = lines
        .next()
        .ok_or_else(|| "manifest is empty".to_string())?;
    let hdr_rest = header
        .strip_prefix("# schema=1 root=")
        .ok_or_else(|| format!("invalid manifest header: {header}"))?;
    let (expected_root, count_part) = hdr_rest
        .split_once(" count=")
        .ok_or_else(|| format!("invalid manifest header count: {header}"))?;
    let expected_count: usize = count_part
        .trim()
        .parse()
        .map_err(|_| format!("invalid manifest count: {count_part}"))?;
    if expected_count == 0 {
        return Err("manifest count=0 is rejected (INV-03)".to_string());
    }

    // 조작된 거대 `count=` 헤더로 인한 사전 할당 OOM abort를 막기 위해 실제 행 수 이하로 초기 용량을 제한한다.
    let line_bound = raw.bytes().filter(|&b| b == b'\n').count();
    let mut expected_entries = Vec::with_capacity(expected_count.min(line_bound));
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((sha, rest)) = line.split_once("  ") else {
            return Err(format!("invalid manifest row: {line}"));
        };
        let Some((size_s, rel_path)) = rest.split_once("  ") else {
            return Err(format!("invalid manifest row: {line}"));
        };
        let size: u64 = size_s
            .parse()
            .map_err(|_| format!("invalid manifest size in row: {line}"))?;
        expected_entries.push(ManifestEntry {
            rel_path: rel_path.to_string(),
            size,
            sha256: sha.to_string(),
        });
    }

    if expected_entries.len() != expected_count {
        return Err(format!(
            "manifest count mismatch: header={expected_count} rows={}",
            expected_entries.len()
        ));
    }
    let header_check_root = compute_root_hash(&expected_entries);
    if header_check_root != expected_root {
        return Err(format!(
            "manifest self-root mismatch: expected={expected_root} got={header_check_root}"
        ));
    }

    let actual_entries = scan_snap_entries_excluding(snap_dir, Some(manifest_path))
        .map_err(|e| format!("failed to scan snapshot {}: {e}", snap_dir.display()))?;
    if actual_entries.len() != expected_entries.len() {
        return Err(format!(
            "snapshot file count mismatch: expected={} actual={}",
            expected_entries.len(),
            actual_entries.len()
        ));
    }
    for (exp, act) in expected_entries.iter().zip(actual_entries.iter()) {
        if exp != act {
            return Err(format!(
                "snapshot entry mismatch for {}: expected=({}, {}) actual=({}, {})",
                exp.rel_path, exp.size, exp.sha256, act.size, act.sha256
            ));
        }
    }
    Ok((expected_root.to_string(), actual_entries.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "klaw_audit_manifest_{tag}_{nanos}_{}",
            next_tmp_seq()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn inv10_snap_manifest_seal_and_tamper_detection() {
        let dir = temp_dir("seal");
        let sub = dir.join("law");
        fs::create_dir_all(&sub).unwrap();
        let f1 = sub.join("0001.xml");
        let f2 = dir.join("0002.xml");
        fs::write(&f1, b"<law>alpha</law>").unwrap();
        fs::write(&f2, b"<law>beta</law>").unwrap();
        let manifest = dir.join(DEFAULT_MANIFEST_NAME);

        // 음성 대조: 무변조 스냅샷은 결정적 봉인·검증 통과
        let root1 = write_snap_manifest(&dir, &manifest).unwrap();
        let content1 = fs::read_to_string(&manifest).unwrap();
        let root2 = write_snap_manifest(&dir, &manifest).unwrap();
        let content2 = fs::read_to_string(&manifest).unwrap();
        assert_eq!(root1, root2);
        assert_eq!(content1, content2);
        let (vroot, vcount) = verify_snap_manifest(&dir, &manifest).unwrap();
        assert_eq!(vroot, root1);
        assert_eq!(vcount, 2);

        // 양성 대조: XML 1바이트 변조 시 매니페스트 검증 실패
        fs::write(&f1, b"<law>alphA</law>").unwrap();
        let err = verify_snap_manifest(&dir, &manifest).unwrap_err();
        assert!(err.contains("mismatch"), "unexpected error: {err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage0_repro_empty_snapshot_and_custom_manifest_self_inclusion() {
        // 반례 1 (INV-03): 0건 빈 스냅샷 봉인·검증 모두 공허 통과 금지
        let empty_dir = temp_dir("empty_snap");
        let empty_manifest = empty_dir.join(DEFAULT_MANIFEST_NAME);
        assert!(
            write_snap_manifest(&empty_dir, &empty_manifest).is_err(),
            "sealing an empty snapshot (0 files) must fail instead of vacuous Ok"
        );
        let zero_root = compute_root_hash(&[]);
        fs::write(
            &empty_manifest,
            format!("# schema=1 root={zero_root} count=0\n"),
        )
        .unwrap();
        assert!(
            verify_snap_manifest(&empty_dir, &empty_manifest).is_err(),
            "verifying a count=0 manifest must fail (INV-03)"
        );
        let _ = fs::remove_dir_all(&empty_dir);

        // 반례 2: 스냅샷 내부 커스텀 매니페스트 경로(`--out <snap>/custom.sha256`) 자기 포함 금지 및 재봉인 멱등성
        let dir = temp_dir("custom_out");
        fs::write(dir.join("0001.xml"), b"<law>ok</law>").unwrap();
        let custom_manifest = dir.join("custom.sha256");
        let r1 = write_snap_manifest(&dir, &custom_manifest).unwrap();
        let (vr, vc) = verify_snap_manifest(&dir, &custom_manifest)
            .expect("custom manifest inside snapshot must verify without self-inclusion");
        assert_eq!(vr, r1);
        assert_eq!(vc, 1);
        let r2 = write_snap_manifest(&dir, &custom_manifest).unwrap();
        assert_eq!(r1, r2, "re-sealing custom manifest inside snapshot must be idempotent");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn inv10_snap_manifest_rejects_symlinks_loudly() {
        let dir = temp_dir("symlink_reject");
        let real = dir.join("0001.xml");
        fs::write(&real, b"<law>ok</law>").unwrap();
        std::os::unix::fs::symlink(&real, dir.join("link.xml")).unwrap();
        let manifest = dir.join(DEFAULT_MANIFEST_NAME);
        let err = write_snap_manifest(&dir, &manifest).unwrap_err();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn inv10_reserved_manifest_name_and_staging_temp_controls() {
        // 1. NEG (정상 허용): 외부 매니페스트 경로 봉인·검증 및 일반 `.xml`/`tmp` 포함 정상 파일명 수용
        let dir = temp_dir("ext_clean");
        let ext_dir = temp_dir("ext_out");
        fs::write(dir.join("0001.xml"), b"<law>one</law>").unwrap();
        fs::write(dir.join("notes.tmp.xml"), b"<law>two</law>").unwrap();
        let ext_manifest = ext_dir.join("external_snap.sha256");

        let root_clean = write_snap_manifest(&dir, &ext_manifest)
            .expect("NEG: clean snapshot with external manifest must seal");
        let (vroot, vcount) = verify_snap_manifest(&dir, &ext_manifest)
            .expect("NEG: clean snapshot with external manifest must verify");
        assert_eq!(vroot, root_clean);
        assert_eq!(vcount, 2);

        // 2. POS (BLK-1a): 외부 매니페스트 사용 중 스냅샷 루트에 예약명 `snap_manifest.sha256` 정규 파일이 끼어들면
        // 침묵 제외 없이 봉인·검증 모두 즉시 거부해야 한다.
        let rogue_reserved = dir.join(DEFAULT_MANIFEST_NAME);
        fs::write(&rogue_reserved, b"stale manifest payload\n").unwrap();
        let verify_err = verify_snap_manifest(&dir, &ext_manifest)
            .expect_err("POS: stale root snap_manifest.sha256 must fail external verification");
        assert!(
            verify_err.contains("reserved manifest") || verify_err.contains(DEFAULT_MANIFEST_NAME),
            "unexpected error: {verify_err}"
        );
        let seal_err = write_snap_manifest(&dir, &ext_manifest)
            .expect_err("POS: stale root snap_manifest.sha256 must fail external sealing");
        assert_eq!(seal_err.kind(), io::ErrorKind::InvalidData);
        fs::remove_file(&rogue_reserved).unwrap();

        // 복구 확인 (NEG): 오염 파일 제거 후 외부 검증 재통과
        assert_eq!(
            verify_snap_manifest(&dir, &ext_manifest).unwrap(),
            (root_clean.clone(), 2)
        );

        // 3. POS (BLK-1b, Unix): 예약명 `snap_manifest.sha256`이 심볼릭 링크인 경우 외부 매니페스트뿐 아니라
        // 기본 매니페스트 경로에서도 타입 검사 전 침묵 제외 없이 거부해야 한다.
        #[cfg(unix)]
        {
            // 링크 대상을 현 스냅샷의 실제 유효 매니페스트 본문으로 두어 헤더 파싱 실패가 아니라
            // collect_entries의 symlink 선행 검사(INV-05)가 실제로 거부하는지 판별한다.
            let outside_target = ext_dir.join("outside_valid_manifest.sha256");
            let valid_manifest_bytes = fs::read(&ext_manifest).unwrap();
            fs::write(&outside_target, &valid_manifest_bytes).unwrap();
            std::os::unix::fs::symlink(&outside_target, &rogue_reserved).unwrap();

            let ext_sym_err = verify_snap_manifest(&dir, &ext_manifest)
                .expect_err("POS: symlink named snap_manifest.sha256 must fail external verify");
            assert!(
                ext_sym_err.contains("symlink"),
                "expected symlink rejection, got: {ext_sym_err}"
            );
            let def_sym_seal_err = write_snap_manifest(&dir, &rogue_reserved)
                .expect_err("POS: symlink at default manifest path must fail seal");
            assert_eq!(def_sym_seal_err.kind(), io::ErrorKind::InvalidData);
            let def_sym_verify_err = verify_snap_manifest(&dir, &rogue_reserved).expect_err(
                "POS: symlink at default manifest path pointing to valid manifest must fail verify",
            );
            assert!(
                def_sym_verify_err.contains("symlink"),
                "expected symlink rejection (not header parse failure), got: {def_sym_verify_err}"
            );
            fs::remove_file(&rogue_reserved).unwrap();
        }

        // 4. POS (BLK-1c): 스냅샷 내부 커스텀 매니페스트(`<snap>/custom.sha256`) 사용 시에도 루트 `snap_manifest.sha256` 침묵 제외 차단
        let custom_in_snap = dir.join("custom.sha256");
        fs::write(&rogue_reserved, b"stale default manifest\n").unwrap();
        assert!(
            write_snap_manifest(&dir, &custom_in_snap).is_err(),
            "POS: root snap_manifest.sha256 must not be silently skipped when sealing custom.sha256"
        );
        fs::remove_file(&rogue_reserved).unwrap();
        let custom_root = write_snap_manifest(&dir, &custom_in_snap)
            .expect("NEG: custom manifest inside clean snapshot must seal");
        assert_eq!(
            verify_snap_manifest(&dir, &custom_in_snap).unwrap(),
            (custom_root, 2)
        );
        fs::remove_file(&custom_in_snap).unwrap();

        // 5. POS (BLK-2): 크래시 잔재·동시 봉인 스테이징 임시 파일(`.snap_manifest.sha256.tmp.*`, `.<custom>.tmp.<pid>.<seq>`)이
        // 일반 항목으로 봉인·오염되지 않고 봉인·검증 모두 즉시 거부되는지 검증
        let default_manifest = dir.join(DEFAULT_MANIFEST_NAME);
        for tmp_residue in [
            ".snap_manifest.sha256.tmp.424242.0",
            ".snap_manifest.sha256.tmp",
            ".custom.sha256.tmp.99999.7",
        ] {
            let p = dir.join(tmp_residue);
            fs::write(&p, b"partial staging residue").unwrap();
            let err_def = write_snap_manifest(&dir, &default_manifest)
                .expect_err("POS: staging temp residue must be rejected during default seal");
            assert_eq!(err_def.kind(), io::ErrorKind::InvalidData);
            let err_ext = verify_snap_manifest(&dir, &ext_manifest)
                .expect_err("POS: staging temp residue must be rejected during external verify");
            assert!(
                err_ext.contains("staging temporary file"),
                "unexpected error for {tmp_residue}: {err_ext}"
            );
            fs::remove_file(&p).unwrap();
        }

        // 잔재 정리 후 기본 매니페스트 정상 봉인·재봉인·검증 통과 (NEG)
        let def_root1 = write_snap_manifest(&dir, &default_manifest).unwrap();
        let def_root2 = write_snap_manifest(&dir, &default_manifest).unwrap();
        assert_eq!(def_root1, def_root2);
        assert_eq!(
            verify_snap_manifest(&dir, &default_manifest).unwrap(),
            (def_root1, 2)
        );

        // 6. POS: 거대 `count=` 조작 헤더 검증 시 OOM abort 없이 정상 `Err` 반환
        let forged = ext_dir.join("forged_huge_count.sha256");
        fs::write(
            &forged,
            format!("# schema=1 root={root_clean} count=18446744073709551615\n"),
        )
        .unwrap();
        let forged_err = verify_snap_manifest(&dir, &forged)
            .expect_err("POS: huge forged count must return Err without OOM abort");
        assert!(
            forged_err.contains("mismatch") || forged_err.contains("invalid manifest count"),
            "unexpected error: {forged_err}"
        );

        // 7. POS/NEG (validNB-1 & validNB-2):
        // - 스냅샷 내부 `--out` 경로가 스테이징 임시 파일 패턴(`.x.tmp.1.2`, `.snap_manifest.sha256.tmp`, `.snap_manifest.sha256.tmp.*`, 하위 경로) 또는
        //   루트 예약명 디렉터리와 겹치면 첫 봉인 단계에서부터 대칭적으로 거부하고 디스크 잔재를 남기지 않아야 한다 (POS).
        // - 반면 매처 범위 밖 접미사(`.snap_manifest.sha256.tmpfoo`) 일반 파일과 스냅샷 외부 출력 경로(`ext_dir/.ext.tmp.1.2`)는
        //   봉인·검증 모두 정상 수용되어야 한다 (NEG).
        fs::remove_file(&default_manifest).unwrap();
        for colliding_rel in [
            ".x.tmp.1.2",
            ".snap_manifest.sha256.tmp",
            ".snap_manifest.sha256.tmp.99",
            "sub/.x.tmp.1.2",
            ".sub.tmp.1.2/custom.sha256",
            "snap_manifest.sha256/custom.sha256",
        ] {
            let bad_out = dir.join(colliding_rel);
            let seal_err = write_snap_manifest(&dir, &bad_out).expect_err(
                "POS: in-snapshot manifest output colliding with staging temp/reserved dir must fail seal",
            );
            assert_eq!(
                seal_err.kind(),
                io::ErrorKind::InvalidData,
                "unexpected kind for {colliding_rel}: {seal_err}"
            );
            assert!(
                !bad_out.exists(),
                "failed colliding seal must not create output file: {colliding_rel}"
            );
        }
        assert!(
            !dir.join("sub").exists()
                && !dir.join(".sub.tmp.1.2").exists()
                && !dir.join(DEFAULT_MANIFEST_NAME).exists(),
            "failed colliding seal must not create intermediate directories inside snapshot"
        );

        // 수동으로 스테이징 충돌 경로에 유효 매니페스트 본문을 기록해 두어도 verify가 대칭적으로 거부하는지 확인 (POS)
        let manual_colliding = dir.join(".x.tmp.1.2");
        let valid_body = fs::read(&ext_manifest).unwrap();
        fs::write(&manual_colliding, &valid_body).unwrap();
        let colliding_verify_err = verify_snap_manifest(&dir, &manual_colliding)
            .expect_err("POS: in-snapshot colliding manifest path must also fail verify");
        assert!(
            colliding_verify_err.contains("INV-07"),
            "expected INV-07 staging temp rejection, got: {colliding_verify_err}"
        );
        fs::remove_file(&manual_colliding).unwrap();

        // 매처 범위 밖(`.tmp` 뒤가 `.`이 아닌 `.snap_manifest.sha256.tmpfoo`)은 일반 코퍼스 파일로 정상 봉인·검증 (NEG)
        let non_tmp_file = dir.join(".snap_manifest.sha256.tmpfoo");
        fs::write(&non_tmp_file, b"<law>three</law>").unwrap();
        let ext_weird_out = ext_dir.join(".ext.tmp.1.2");
        let root_three = write_snap_manifest(&dir, &ext_weird_out)
            .expect("NEG: external output path and .tmpfoo regular file must seal cleanly");
        assert_eq!(
            verify_snap_manifest(&dir, &ext_weird_out)
                .expect("NEG: external output path and .tmpfoo regular file must verify cleanly"),
            (root_three.clone(), 3)
        );
        let def_root_three = write_snap_manifest(&dir, &default_manifest)
            .expect("NEG: default manifest with .tmpfoo regular file must seal cleanly");
        assert_eq!(def_root_three, root_three);
        assert_eq!(
            verify_snap_manifest(&dir, &default_manifest).unwrap(),
            (def_root_three, 3)
        );

        // 8. POS/NEG (validNB-4):
        // - 미생성 중간 디렉터리(또는 정규 파일)를 거치는 `..` 경로(`<snap>/newdir/../custom.sha256` 등)는
        //   기존 `custom.sha256`이 이미 존재하더라도 자기 포함·유령 디렉터리 생성 없이 봉인·검증 모두 대칭 거부되어야 한다 (POS).
        // - 반면 실제 존재하는 하위 디렉터리를 거치는 `..` 경로(`<snap>/existing_sub/../custom.sha256`)와
        //   미생성 꼬리의 `.`(`CurDir`) 경로(`<snap>/./newsub/./sub_custom.sha256`)는 봉인·검증·재봉인 멱등성을 모두 만족해야 한다 (NEG).
        fs::remove_file(&default_manifest).unwrap();
        let preseeded_custom = dir.join("custom.sha256");
        let root_custom_initial = write_snap_manifest(&dir, &preseeded_custom)
            .expect("NEG: initial custom.sha256 seal must succeed");
        let initial_custom_bytes = fs::read(&preseeded_custom).unwrap();

        for missing_dotdot in [
            "newdir/../custom.sha256",
            ".bad.tmp.1.2/../custom.sha256",
            "0001.xml/../custom.sha256",
        ] {
            let bad_dotdot = dir.join(missing_dotdot);
            let seal_err = write_snap_manifest(&dir, &bad_dotdot).expect_err(
                "POS: '..' traversing non-existent/non-dir intermediate path must fail seal",
            );
            assert_eq!(
                seal_err.kind(),
                io::ErrorKind::InvalidData,
                "unexpected error kind for {missing_dotdot}: {seal_err}"
            );
            let verify_err = verify_snap_manifest(&dir, &bad_dotdot).expect_err(
                "POS: '..' traversing non-existent/non-dir intermediate path must fail verify",
            );
            assert!(
                verify_err.contains("INV-07"),
                "expected INV-07 rejection for {missing_dotdot}, got: {verify_err}"
            );
        }
        assert!(
            !dir.join("newdir").exists() && !dir.join(".bad.tmp.1.2").exists(),
            "failed missing-dir '..' seal must not create intermediate directories"
        );
        assert_eq!(
            fs::read(&preseeded_custom).unwrap(),
            initial_custom_bytes,
            "failed missing-dir '..' seal must preserve pre-existing custom.sha256 untouched"
        );

        // 실제 존재하는 하위 디렉터리를 거치는 `..` 경로(기존 대상 `custom.sha256` 존재 상태)의 봉인·검증·재봉인 멱등성 (NEG)
        let existing_sub = dir.join("existing_sub");
        fs::create_dir_all(&existing_sub).unwrap();
        fs::write(existing_sub.join("sub.xml"), b"<law>four</law>").unwrap();
        let existing_dotdot_custom = dir.join("existing_sub/../custom.sha256");
        let root_via_existing1 = write_snap_manifest(&dir, &existing_dotdot_custom)
            .expect("NEG: '..' through existing subdirectory with pre-existing target must seal without self-inclusion");
        assert_ne!(root_via_existing1, root_custom_initial);
        assert_eq!(
            verify_snap_manifest(&dir, &existing_dotdot_custom)
                .expect("NEG: '..' through existing subdirectory must verify cleanly"),
            (root_via_existing1.clone(), 4)
        );
        assert_eq!(
            verify_snap_manifest(&dir, &preseeded_custom).unwrap(),
            (root_via_existing1.clone(), 4)
        );
        let root_via_existing2 = write_snap_manifest(&dir, &existing_dotdot_custom)
            .expect("NEG: re-sealing '..' through existing subdirectory must succeed");
        assert_eq!(
            root_via_existing1, root_via_existing2,
            "re-sealing via existing_sub/../custom.sha256 must be idempotent"
        );
        fs::remove_file(&preseeded_custom).unwrap();

        // 미생성 꼬리의 `.`(`CurDir`) 정규화 및 봉인·검증·재봉인 멱등성 (NEG)
        let curdir_missing_tail = dir.join("./newsub/./sub_custom.sha256");
        let root_curdir1 = write_snap_manifest(&dir, &curdir_missing_tail)
            .expect("NEG: '.' in missing tail must normalize and seal without self-inclusion");
        assert_eq!(
            verify_snap_manifest(&dir, &curdir_missing_tail)
                .expect("NEG: '.' in missing tail must verify cleanly"),
            (root_curdir1.clone(), 4)
        );
        let root_curdir2 = write_snap_manifest(&dir, &curdir_missing_tail)
            .expect("NEG: re-sealing '.' path after creation must succeed");
        assert_eq!(
            root_curdir1, root_curdir2,
            "re-sealing ./newsub/./sub_custom.sha256 must be idempotent"
        );

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&ext_dir);
    }
}
