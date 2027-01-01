//! 스냅샷 파일 쓰기·경로 조립의 공통 경계 (#767).
//!
//! - `atomic_write` 는 같은 디렉터리의 고유한 임시 파일을 `O_EXCL` 로 열어 쓰고 fsync 한 뒤
//!   rename 한다. 고정 `.part` 이름을 쓰지 않으므로 같은 스냅샷에 두 프로세스가 겹쳐도 서로의
//!   임시 파일을 덮지 않고, 미리 만들어 둔 심볼릭 링크를 따라가 링크 대상을 절삭하지 않는다.
//! - `is_safe_serial` / `safe_body_path` 는 일련번호를 단일 경로 컴포넌트로만 쓴다.

use anyhow::{anyhow, Context, Result};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// `path` 와 같은 디렉터리에 두는 고유 임시 파일 경로. 이름 앞에 점을 붙여 목록에서 숨긴다.
fn unique_temp_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "out".to_string());
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = format!(".{name}.{}.{seq}.tmp", std::process::id());
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(tmp),
        _ => PathBuf::from(tmp),
    }
}

/// 같은 디렉터리 임시 파일에 쓰고 fsync 한 뒤 rename 한다. 실패하면 임시 파일을 지운다.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let part = unique_temp_path(path);
    let mut created = false;
    let res = (|| -> Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)
            .with_context(|| format!("create temp {}", part.display()))?;
        created = true;
        f.write_all(data)
            .with_context(|| format!("write temp {}", part.display()))?;
        f.sync_all()
            .with_context(|| format!("fsync temp {}", part.display()))?;
        drop(f);
        std::fs::rename(&part, path)
            .with_context(|| format!("rename {} -> {}", part.display(), path.display()))?;
        Ok(())
    })();
    if res.is_err() && created {
        // 만들지 못한 임시 파일(EEXIST 등)은 남의 파일일 수 있어 지우지 않는다.
        let _ = std::fs::remove_file(&part);
    }
    res
}

/// 하드링크(불가하면 복사)로 `src` 를 `dst` 에 원자적으로 놓는다. 임시 이름은 고유하다.
#[allow(dead_code)]
pub fn hardlink_or_copy(src: &Path, dst: &Path) -> Result<()> {
    let tmp = unique_temp_path(dst);
    let res = (|| -> Result<()> {
        if std::fs::hard_link(src, &tmp).is_err() {
            std::fs::copy(src, &tmp)
                .with_context(|| format!("copy {} -> {}", src.display(), tmp.display()))?;
        }
        std::fs::rename(&tmp, dst)
            .with_context(|| format!("rename {} -> {}", tmp.display(), dst.display()))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// 파일 잠금(flock). 내부 `File` 이 drop 되어 닫힐 때 커널이 잠금을 자동 해제한다 (#911).
pub struct FileLock(#[allow(dead_code)] std::fs::File);

fn open_lock_file_no_follow(path: &Path) -> Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
        }
    }
    for _ in 0..8 {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(f) => return Ok(f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let sm = match std::fs::symlink_metadata(path) {
                    Ok(m) => m,
                    Err(e2) if e2.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e2) => return Err(e2).with_context(|| format!("stat lock {}", path.display())),
                };
                if sm.file_type().is_symlink() || !sm.file_type().is_file() {
                    return Err(anyhow!("refusing non-regular lock file {}", path.display()));
                }
                let f = match std::fs::OpenOptions::new().read(true).write(true).open(path) {
                    Ok(f) => f,
                    Err(e2) if e2.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e2) => return Err(e2).with_context(|| format!("open lock {}", path.display())),
                };
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    let fm = f
                        .metadata()
                        .with_context(|| format!("fstat lock {}", path.display()))?;
                    if !fm.file_type().is_file() || fm.dev() != sm.dev() || fm.ino() != sm.ino() {
                        continue;
                    }
                }
                return Ok(f);
            }
            Err(e) => return Err(e).with_context(|| format!("open lock {}", path.display())),
        }
    }
    Err(anyhow!("exhausted retries opening lock {}", path.display()))
}

#[cfg(unix)]
fn flock_file(f: &std::fs::File, operation: i32, path: &Path) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    loop {
        if unsafe { flock(f.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(anyhow!("flock {}: {e}", path.display()));
    }
}

#[cfg(unix)]
#[allow(dead_code)]
pub fn lock_exclusive_file(path: &Path) -> Result<FileLock> {
    let f = open_lock_file_no_follow(path)?;
    flock_file(&f, 2, path)?;
    Ok(FileLock(f))
}

#[cfg(unix)]
#[allow(dead_code)]
pub fn lock_shared_file(path: &Path) -> Result<FileLock> {
    let f = open_lock_file_no_follow(path)?;
    flock_file(&f, 1, path)?;
    Ok(FileLock(f))
}

/// 종료 신호를 보며 배타 잠금을 기다린다. 잠금을 쥔 다른 프로세스가 끝날 때까지
/// SIGINT/SIGTERM 을 받아도 종료하지 못하는 일이 없도록, 비차단 flock 을 짧은
/// 간격으로 다시 시도하고 `shutdown` 이 서면 `None` 을 돌려준다.
/// 블로킹 대기이므로 async 맥락에서는 `spawn_blocking` 안에서 불러야 한다.
#[cfg(unix)]
#[allow(dead_code)]
pub fn lock_exclusive_file_cancellable(
    path: &Path,
    shutdown: &std::sync::atomic::AtomicBool,
) -> Result<Option<FileLock>> {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    let f = open_lock_file_no_follow(path)?;
    loop {
        if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(None);
        }
        // LOCK_EX | LOCK_NB
        if unsafe { flock(f.as_raw_fd(), 2 | 4) } == 0 {
            return Ok(Some(FileLock(f)));
        }
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if e.kind() != std::io::ErrorKind::WouldBlock {
            return Err(anyhow!("flock {}: {e}", path.display()));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[cfg(not(unix))]
#[allow(dead_code)]
pub fn lock_exclusive_file(path: &Path) -> Result<FileLock> {
    let f = open_lock_file_no_follow(path)?;
    Ok(FileLock(f))
}

#[cfg(not(unix))]
#[allow(dead_code)]
pub fn lock_shared_file(path: &Path) -> Result<FileLock> {
    lock_exclusive_file(path)
}

#[cfg(not(unix))]
#[allow(dead_code)]
pub fn lock_exclusive_file_cancellable(
    path: &Path,
    shutdown: &std::sync::atomic::AtomicBool,
) -> Result<Option<FileLock>> {
    if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
        return Ok(None);
    }
    lock_exclusive_file(path).map(Some)
}

/// 비동기 컨텍스트에서 Tokio 워커 스레드를 블로킹하지 않고 배타적 파일 잠금을 획득한다 (#911).
pub async fn lock_exclusive_file_async(path: PathBuf) -> Result<FileLock> {
    tokio::task::spawn_blocking(move || lock_exclusive_file(&path))
        .await
        .map_err(|e| anyhow!("lock task join error: {e}"))?
}

/// 본문 파일명(`<serial>.xml`)으로 안전하게 쓸 수 있는 단일 경로 컴포넌트인지 검사한다 (#635).
pub fn is_safe_serial(s: &str) -> bool {
    if s.is_empty() || s == "." || s == ".." || s.contains("..") {
        return false;
    }
    if s.chars()
        .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return false;
    }
    let mut comps = Path::new(s).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// `body_dir` 하위 `<serial>.xml` 경로를 안전하게 조립한다. 경로 탈출 시 오류를 반환한다 (#635).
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

pub fn safe_body_path(body_dir: &Path, serial: &str) -> Result<PathBuf> {
    if !is_safe_serial(serial) {
        return Err(anyhow!("unsafe serial path component: '{serial}'"));
    }
    Ok(body_dir.join(body_file_name(serial)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "klaw_fetch_fsutil_{tag}_{}_{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn atomic_write_does_not_follow_preseeded_symlink_part() {
        let dir = tmpdir("symlink");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"original").unwrap();
        let target = dir.join("out.xml");
        // 예전 구현이 쓰던 고정 임시 파일 이름 자리에 심볼릭 링크를 미리 둔다.
        #[cfg(unix)]
        std::os::unix::fs::symlink(&victim, dir.join("out.xml.part")).unwrap();

        atomic_write(&target, b"new contents").unwrap();

        assert_eq!(std::fs::read(&victim).unwrap(), b"original");
        assert_eq!(std::fs::read(&target).unwrap(), b"new contents");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_replaces_existing_file_and_leaves_no_part() {
        let dir = tmpdir("replace");
        let target = dir.join("status.json");
        std::fs::write(&target, b"old").unwrap();
        atomic_write(&target, b"{\"a\":1}").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"a\":1}");
        assert!(!dir.join("status.json.part").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn safe_serial_rejects_traversal_and_separators() {
        assert!(!is_safe_serial("../evil"));
        assert!(!is_safe_serial("a/b"));
        assert!(!is_safe_serial(r"a\b"));
        assert!(!is_safe_serial(""));
        assert!(is_safe_serial("253527_20270101"));
        assert!(safe_body_path(Path::new("/tmp/body"), "../../evil").is_err());
    }

    #[test]
    fn safe_body_path_hashes_long_composite_serial() {
        // lstrm 실측: 쉼표로 이어진 법령용어ID 집합 serial 은 파일명 상한을 넘는다.
        let long = vec!["5413257"; 60].join(",");
        let path = safe_body_path(Path::new("/tmp/body"), &long).unwrap();
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("long-sha256-") && name.ends_with(".xml"), "{name}");
        assert!(name.len() <= 240, "{name}");
        // 결정적이고, 다른 serial 은 다른 파일명으로 갈린다.
        assert_eq!(path, safe_body_path(Path::new("/tmp/body"), &long).unwrap());
        let other = vec!["5413258"; 60].join(",");
        assert_ne!(path, safe_body_path(Path::new("/tmp/body"), &other).unwrap());
        // 경계: 200바이트는 그대로, 201바이트는 해시한다.
        assert_eq!(body_file_name(&"1".repeat(200)), format!("{}.xml", "1".repeat(200)));
        assert!(body_file_name(&"1".repeat(201)).starts_with("long-sha256-"));
        // 해시 파일명 모양의 짧은 serial 도 해시해 충돌을 막는다.
        let fake = format!("long-sha256-{}", "a".repeat(64));
        assert_ne!(body_file_name(&fake), format!("{fake}.xml"));
        let fake_upper = format!("long-sha256-{}", "A".repeat(64));
        assert_ne!(body_file_name(&fake_upper), format!("{fake_upper}.xml"));
        assert!(safe_body_path(Path::new("/tmp/body"), &"../".repeat(100)).is_err());
        // 짧은 serial 은 종전 파일명을 유지한다.
        assert_eq!(
            safe_body_path(Path::new("/tmp/body"), "253527").unwrap(),
            Path::new("/tmp/body/253527.xml")
        );
        // 해시 경로에 실제로 쓸 수 있다.
        let dir = tmpdir("longserial");
        let target = safe_body_path(&dir, &long).unwrap();
        atomic_write(&target, b"<x/>").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"<x/>");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
