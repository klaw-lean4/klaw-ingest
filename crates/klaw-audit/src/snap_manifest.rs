//! 스냅샷 원문 디렉터리의 결정적 SHA-256 봉인 매니페스트(`snap_manifest.sha256`) 생성·검증 (#22).
//!
//! 형식:
//! ```text
//! # schema=1 root=<64-hex> count=<N>
//! <64-hex-sha256>  <size-bytes>  <rel-path-posix>
//! ```
//!
//! - 빈 스냅샷(`count == 0`)은 봉인·검증 모두 오류로 거부한다 (`INV-03`).
//! - 심볼릭 링크·특수 파일·비UTF-8 파일명은 침묵 제외하지 않고 즉시 오류로 거부한다 (`INV-05`).
//! - 스냅샷 내부 매니페스트 파일 자신(기본명 및 `--out`/`--manifest` 지정 경로)은 자기 포함을 방지한다.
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

/// 매니페스트 출력 경로가 `snap_dir` 내부를 가리키면 그 POSIX 상대 경로를 계산해 자기 포함을 막는다.
fn resolve_manifest_rel_inside_snap(snap_dir: &Path, manifest_path: &Path) -> Option<String> {
    let snap_canon = fs::canonicalize(snap_dir).unwrap_or_else(|_| snap_dir.to_path_buf());
    let mf_abs: PathBuf = match manifest_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            let base = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            match manifest_path.file_name() {
                Some(name) => base.join(name),
                None => base,
            }
        }
        _ => match manifest_path.file_name() {
            Some(name) => {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                let cwd_c = fs::canonicalize(&cwd).unwrap_or(cwd);
                cwd_c.join(name)
            }
            None => return None,
        },
    };
    let rel = mf_abs.strip_prefix(&snap_canon).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        let s = comp.as_os_str().to_str()?;
        parts.push(s);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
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
        // 진행 중 원자적 매니페스트 스테이징 임시 파일(`.*.tmp.<pid>.<seq>`)은 건너뛰지 않고
        // 매니페스트 쓰기 전에 스캔이 끝나므로 일반 파일과 구분된다.
        let rel_posix = if rel_prefix.is_empty() {
            name_str.to_string()
        } else {
            format!("{rel_prefix}/{name_str}")
        };
        if rel_posix == DEFAULT_MANIFEST_NAME || exclude_rel == Some(rel_posix.as_str()) {
            continue;
        }
        let ft = ent.file_type()?;
        if ft.is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("symlink entry is not allowed in sealed snapshot: {rel_posix}"),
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

pub fn scan_snap_entries(snap_dir: &Path) -> io::Result<Vec<ManifestEntry>> {
    scan_snap_entries_excluding(snap_dir, None)
}

fn scan_snap_entries_excluding(
    snap_dir: &Path,
    manifest_path: Option<&Path>,
) -> io::Result<Vec<ManifestEntry>> {
    let exclude_rel = manifest_path.and_then(|mp| resolve_manifest_rel_inside_snap(snap_dir, mp));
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

    let mut expected_entries = Vec::with_capacity(expected_count);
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
}
