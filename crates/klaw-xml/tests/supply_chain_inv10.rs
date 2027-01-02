//! 이슈 #28 공급망·워크플로·매니페스트 피처 일원화 INV-10 음성·양성 대조 시험 (`INV-06`, `INV-08`, `INV-10`).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

fn strip_yaml_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut esc = false;
    let mut prev_ws = true;
    for (i, ch) in line.char_indices() {
        if let Some(q) = quote {
            if esc {
                esc = false;
            } else if q == '"' && ch == '\\' {
                esc = true;
            } else if ch == q {
                quote = None;
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
            prev_ws = false;
            continue;
        } else if ch == '#' && prev_ws {
            return &line[..i];
        }
        prev_ws = ch.is_whitespace();
    }
    line
}

fn is_lower_hex_40(s: &str) -> bool {
    s.len() == 40
        && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && !s.bytes().all(|b| b == b'0')
}

fn audit_supply_chain(root: &Path) -> Vec<String> {
    let mut errs = Vec::new();

    // 1. Workflows: 40-char lowercase commit SHA pinning & top-level `permissions: contents: read`
    let wf_dir = root.join(".github/workflows");
    let mut wf_files: Vec<PathBuf> = match fs::read_dir(&wf_dir) {
        Ok(rd) => rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|x| x.to_str())
                        .is_some_and(|e| e == "yml" || e == "yaml")
            })
            .collect(),
        Err(e) => {
            errs.push(format!("missing workflows dir: {e}"));
            Vec::new()
        }
    };
    wf_files.sort();
    if wf_files.is_empty() {
        errs.push("no workflow files found".into());
    }
    for wf in &wf_files {
        let name = wf.file_name().unwrap().to_string_lossy().to_string();
        let text = fs::read_to_string(wf).unwrap_or_default();
        let mut saw_top_perm = false;
        let mut in_top_perm = false;
        let mut top_contents_read = false;
        let mut in_run_block: Option<usize> = None;
        let mut uses_count = 0usize;

        for (idx, raw) in text.lines().enumerate() {
            let indent = raw.len() - raw.trim_start_matches(' ').len();
            if let Some(r_indent) = in_run_block {
                if raw.trim().is_empty() || indent > r_indent {
                    continue;
                }
                in_run_block = None;
            }
            let clean = strip_yaml_comment(raw).trim_end();
            let trimmed = clean.trim();
            if trimmed.is_empty() {
                continue;
            }
            if in_top_perm {
                if indent == 0 {
                    in_top_perm = false;
                } else {
                    if trimmed == "contents: read" {
                        top_contents_read = true;
                    } else {
                        errs.push(format!(
                            "{name}:{}: non-minimal permission `{trimmed}`",
                            idx + 1
                        ));
                    }
                    continue;
                }
            }
            if indent == 0 && trimmed == "permissions:" {
                saw_top_perm = true;
                in_top_perm = true;
                continue;
            }
            let candidate = trimmed.strip_prefix("- ").unwrap_or(trimmed).trim_start();
            let key_indent = raw.len() - raw.trim_start_matches([' ', '-']).len();
            if let Some(rest) = candidate.strip_prefix("run:") {
                let r = rest.trim();
                if r.starts_with('|') || r.starts_with('>') {
                    in_run_block = Some(key_indent);
                }
                continue;
            }
            if let Some(rest) = candidate.strip_prefix("uses:") {
                uses_count += 1;
                let target = rest.trim().trim_matches(['"', '\'']);
                match target.rsplit_once('@') {
                    Some((act, sha)) if act.contains('/') && is_lower_hex_40(sha) => {}
                    _ => errs.push(format!(
                        "{name}:{}: unpinned action `{target}` (expected 40-char lowercase SHA)",
                        idx + 1
                    )),
                }
            }
        }
        if !saw_top_perm || !top_contents_read {
            errs.push(format!(
                "{name}: missing top-level `permissions: contents: read`"
            ));
        }
        if uses_count == 0 {
            errs.push(format!("{name}: zero `uses:` steps"));
        }
    }

    // 2. Dependabot
    let dep_path = root.join(".github/dependabot.yml");
    match fs::read_to_string(&dep_path) {
        Ok(dep) => {
            for req in [
                "version: 2",
                "package-ecosystem: \"cargo\"",
                "package-ecosystem: \"github-actions\"",
                "rustcrypto-digest:",
                "\"sha2\"",
                "\"md-5\"",
            ] {
                if !dep.contains(req) {
                    errs.push(format!("dependabot.yml missing `{req}`"));
                }
            }
            let target_count = dep
                .lines()
                .filter(|l| strip_yaml_comment(l).trim() == "target-branch: \"develop\"")
                .count();
            if target_count != 2 {
                errs.push(format!(
                    "dependabot.yml must pin both ecosystems to target-branch \"develop\" (got {target_count})"
                ));
            }
            let weekly_count = dep
                .lines()
                .filter(|l| strip_yaml_comment(l).trim() == "interval: \"weekly\"")
                .count();
            if weekly_count != 2 {
                errs.push(format!(
                    "dependabot.yml must set weekly schedule for both ecosystems (got {weekly_count})"
                ));
            }
            if dep.to_ascii_lowercase().contains("auto-merge") {
                errs.push("dependabot.yml must not enable auto-merge".into());
            }
        }
        Err(_) => errs.push("missing .github/dependabot.yml".into()),
    }

    // 3. Root Cargo.toml ([workspace.dependencies] feature unification & [profile.release])
    let root_toml = fs::read_to_string(root.join("Cargo.toml")).unwrap_or_default();
    for req in [
        "[workspace.dependencies]",
        "[profile.release]",
        "overflow-checks = true",
        "debug-assertions = true",
        "\"raw_value\"",
        "\"blocking\"",
        "\"stream\"",
    ] {
        if !root_toml.contains(req) {
            errs.push(format!("root Cargo.toml missing `{req}`"));
        }
    }
    if root_toml.contains("overflow-checks = false")
        || root_toml.contains("debug-assertions = false")
    {
        errs.push("root Cargo.toml weakens overflow-checks or debug-assertions".into());
    }

    // 4. Member crates: no dead Cargo.lock, workspace=true deps, publish=false, rust-version="1.100", autobins=false, explicit targets
    let expected_members: BTreeSet<&str> = ["klaw-audit", "klaw-bills", "klaw-fetch", "klaw-xml"]
        .into_iter()
        .collect();
    let mut seen_members = BTreeSet::new();
    if let Ok(rd) = fs::read_dir(root.join("crates")) {
        for ent in rd.flatten() {
            let dir = ent.path();
            if !dir.is_dir() {
                continue;
            }
            let cname = dir.file_name().unwrap().to_string_lossy().to_string();
            seen_members.insert(cname.clone());
            if dir.join("Cargo.lock").exists() {
                errs.push(format!("dead member lockfile: crates/{cname}/Cargo.lock"));
            }
            let mtext = fs::read_to_string(dir.join("Cargo.toml")).unwrap_or_default();
            for req in [
                "publish = false",
                "rust-version = \"1.100\"",
                "autobins = false",
            ] {
                if !mtext.contains(req) {
                    errs.push(format!("crates/{cname}/Cargo.toml missing `{req}`"));
                }
            }
            if dir.join("src/lib.rs").is_file() && !mtext.contains("[lib]") {
                errs.push(format!(
                    "crates/{cname}/Cargo.toml missing explicit `[lib]` for src/lib.rs"
                ));
            }
            if dir.join("src/main.rs").is_file() && !mtext.contains("[[bin]]") {
                errs.push(format!(
                    "crates/{cname}/Cargo.toml missing explicit `[[bin]]` for src/main.rs"
                ));
            }
            let mut in_deps = false;
            for raw in mtext.lines() {
                let line = raw.split('#').next().unwrap_or("").trim();
                if line.is_empty() {
                    continue;
                }
                if line.starts_with('[') {
                    in_deps = line == "[dependencies]"
                        || line == "[dev-dependencies]"
                        || line == "[build-dependencies]";
                    continue;
                }
                if in_deps
                    && !line.contains(".workspace = true")
                    && !line.contains("workspace = true")
                {
                    errs.push(format!(
                        "crates/{cname}/Cargo.toml non-workspace dependency `{line}`"
                    ));
                }
            }
        }
    }
    for exp in expected_members {
        if !seen_members.contains(exp) {
            errs.push(format!("missing expected member crate `{exp}`"));
        }
    }

    errs
}

fn copy_fixture(src_root: &Path, dst_root: &Path) {
    for rel in [
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        ".github/dependabot.yml",
        ".github/workflows/ci.yml",
    ] {
        let s = src_root.join(rel);
        let d = dst_root.join(rel);
        fs::create_dir_all(d.parent().unwrap()).unwrap();
        fs::copy(s, d).unwrap();
    }
    for c in ["klaw-audit", "klaw-bills", "klaw-fetch", "klaw-xml"] {
        let sdir = src_root.join("crates").join(c);
        let ddir = dst_root.join("crates").join(c);
        fs::create_dir_all(ddir.join("src")).unwrap();
        fs::copy(sdir.join("Cargo.toml"), ddir.join("Cargo.toml")).unwrap();
        if sdir.join("src/lib.rs").is_file() {
            fs::write(ddir.join("src/lib.rs"), "").unwrap();
        }
        if sdir.join("src/main.rs").is_file() {
            fs::write(ddir.join("src/main.rs"), "fn main() {}\n").unwrap();
        }
        if sdir.join("src/nts_main.rs").is_file() {
            fs::write(ddir.join("src/nts_main.rs"), "fn main() {}\n").unwrap();
        }
    }
}

#[test]
fn inv10_supply_chain_pinning_positive_and_negative_controls() {
    let real_root = workspace_root();

    // NEG: 실제 저장소 루트는 공급망 고정 검사를 오류 0건으로 통과해야 함
    let errs = audit_supply_chain(&real_root);
    assert!(
        errs.is_empty(),
        "workspace root failed supply-chain audit: {errs:#?}"
    );

    let tmp_base =
        std::env::temp_dir().join(format!("klaw_ingest_sc_inv10_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_base);

    // POS 1: 워크플로에 가변 태그(`@v4`)가 재유입되면 거부해야 함
    let p1 = tmp_base.join("pos_mutable_tag");
    copy_fixture(&real_root, &p1);
    let ci = fs::read_to_string(p1.join(".github/workflows/ci.yml")).unwrap();
    let mut replaced_checkout = false;
    let mutated_ci = ci
        .lines()
        .map(|line| {
            if !replaced_checkout {
                if let Some((prefix, _)) = line.split_once("actions/checkout@") {
                    replaced_checkout = true;
                    return format!("{prefix}actions/checkout@v4");
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    assert!(
        replaced_checkout && mutated_ci != ci,
        "fixture must mutate at least one pinned actions/checkout step"
    );
    fs::write(p1.join(".github/workflows/ci.yml"), mutated_ci).unwrap();
    assert!(
        audit_supply_chain(&p1)
            .iter()
            .any(|e| e.contains("unpinned action")),
        "mutable action tag must be rejected"
    );

    // POS 2: 최소 권한 `permissions: contents: read` 누락 시 거부해야 함
    let p2 = tmp_base.join("pos_missing_perm");
    copy_fixture(&real_root, &p2);
    let ci2 = fs::read_to_string(p2.join(".github/workflows/ci.yml")).unwrap();
    fs::write(
        p2.join(".github/workflows/ci.yml"),
        ci2.replacen("permissions:\n  contents: read\n", "", 1),
    )
    .unwrap();
    assert!(
        audit_supply_chain(&p2)
            .iter()
            .any(|e| e.contains("permissions")),
        "missing permissions block must be rejected"
    );

    // POS 3: dependabot.yml target-branch 가 develop 이 아니면 거부해야 함
    let p3 = tmp_base.join("pos_bad_dependabot");
    copy_fixture(&real_root, &p3);
    let dep = fs::read_to_string(p3.join(".github/dependabot.yml")).unwrap();
    fs::write(
        p3.join(".github/dependabot.yml"),
        dep.replacen("target-branch: \"develop\"", "target-branch: \"main\"", 1),
    )
    .unwrap();
    assert!(
        audit_supply_chain(&p3)
            .iter()
            .any(|e| e.contains("dependabot.yml")),
        "non-develop dependabot target-branch must be rejected"
    );

    // POS 4: 멤버 크레이트 죽은 Cargo.lock, publish=false 누락, 개별 의존성 피처 분기, release 산술 검사 약화 거부
    let p4 = tmp_base.join("pos_bad_manifest");
    copy_fixture(&real_root, &p4);
    fs::write(p4.join("crates/klaw-bills/Cargo.lock"), "# dead lock\n").unwrap();
    let bills_toml = fs::read_to_string(p4.join("crates/klaw-bills/Cargo.toml")).unwrap();
    fs::write(
        p4.join("crates/klaw-bills/Cargo.toml"),
        bills_toml.replacen("publish = false\n", "", 1).replacen(
            "serde_json.workspace = true",
            "serde_json = \"1\"",
            1,
        ),
    )
    .unwrap();
    let root_toml = fs::read_to_string(p4.join("Cargo.toml")).unwrap();
    fs::write(
        p4.join("Cargo.toml"),
        root_toml.replacen("overflow-checks = true", "overflow-checks = false", 1),
    )
    .unwrap();
    let e4 = audit_supply_chain(&p4);
    assert!(e4.iter().any(|e| e.contains("dead member lockfile")));
    assert!(e4.iter().any(|e| e.contains("publish = false")));
    assert!(e4.iter().any(|e| e.contains("non-workspace dependency")));
    assert!(e4.iter().any(|e| e.contains("overflow-checks")));

    let _ = fs::remove_dir_all(&tmp_base);
}

fn extract_gov_pin_assert_script(ci_text: &str) -> Result<String, String> {
    let lines: Vec<&str> = ci_text.lines().collect();
    let mut in_jobs = false;
    let mut cur_job: Option<&str> = None;
    let mut job_indent: Option<usize> = None;
    let mut in_gov_steps = false;
    let mut steps_indent: Option<usize> = None;

    let mut idx = 0usize;
    while idx < lines.len() {
        let raw = lines[idx];
        let clean = strip_yaml_comment(raw).trim_end();
        let trimmed = clean.trim();
        if trimmed.is_empty() {
            idx += 1;
            continue;
        }
        let indent = raw.len() - raw.trim_start_matches(' ').len();
        if !in_jobs {
            if indent == 0 && trimmed == "jobs:" {
                in_jobs = true;
            }
            idx += 1;
            continue;
        }
        if indent == 0 {
            in_jobs = false;
            cur_job = None;
            in_gov_steps = false;
            idx += 1;
            continue;
        }
        if job_indent.is_none() || indent <= job_indent.unwrap() {
            if let Some((jname, rest)) = trimmed.split_once(':') {
                if rest.trim().is_empty() {
                    cur_job = Some(jname.trim());
                    job_indent = Some(indent);
                    in_gov_steps = false;
                    steps_indent = None;
                }
            }
            idx += 1;
            continue;
        }
        if cur_job != Some("governance") {
            idx += 1;
            continue;
        }
        if !in_gov_steps {
            if trimmed == "steps:" {
                in_gov_steps = true;
                steps_indent = Some(indent);
            }
            idx += 1;
            continue;
        }
        if let Some(si) = steps_indent {
            if indent <= si && !trimmed.starts_with('-') {
                in_gov_steps = false;
                idx += 1;
                continue;
            }
        }
        if trimmed == "-" || trimmed.starts_with("- ") {
            let s_ind = indent;
            let first_prop = trimmed.strip_prefix('-').unwrap_or("").trim();
            let mut step_name: Option<&str> = None;
            if let Some(n) = first_prop.strip_prefix("name:") {
                step_name = Some(n.trim().trim_matches(['"', '\'']));
            }
            let mut j = idx + 1;
            let mut has_if = first_prop.starts_with("if:");
            let mut has_coe = first_prop.starts_with("continue-on-error:");
            let mut run_block: Option<String> = None;

            while j < lines.len() {
                let rj = lines[j];
                let cj = strip_yaml_comment(rj).trim_end();
                let tj = cj.trim();
                if tj.is_empty() {
                    j += 1;
                    continue;
                }
                let ind_j = rj.len() - rj.trim_start_matches(' ').len();
                if ind_j <= s_ind {
                    break;
                }
                if ind_j == s_ind + 2 {
                    if let Some(n) = tj.strip_prefix("name:") {
                        step_name = Some(n.trim().trim_matches(['"', '\'']));
                    } else if tj.starts_with("if:") {
                        has_if = true;
                    } else if tj.starts_with("continue-on-error:") {
                        has_coe = true;
                    } else if let Some(rrest) = tj.strip_prefix("run:") {
                        let rheader = rrest.trim();
                        if !rheader.starts_with('|') {
                            return Err(format!(
                                "Assert step `run:` must use literal `|` block scalar, got `{rheader}`"
                            ));
                        }
                        let mut k = j + 1;
                        let mut block_indent: Option<usize> = None;
                        let mut body_lines: Vec<String> = Vec::new();
                        while k < lines.len() {
                            let rk = lines[k];
                            if rk.trim().is_empty() {
                                body_lines.push(String::new());
                                k += 1;
                                continue;
                            }
                            let ind_k = rk.len() - rk.trim_start_matches(' ').len();
                            if ind_k <= ind_j {
                                break;
                            }
                            let bind = *block_indent.get_or_insert(ind_k);
                            if ind_k < bind {
                                break;
                            }
                            body_lines.push(rk[bind..].to_string());
                            k += 1;
                        }
                        while body_lines.last().is_some_and(|l| l.is_empty()) {
                            body_lines.pop();
                        }
                        run_block = Some(body_lines.join("\n") + "\n");
                        j = k;
                        continue;
                    }
                }
                j += 1;
            }

            if step_name == Some("Assert klaw-gov rev and cache key pin literals") {
                if has_if {
                    return Err("Assert step must not define `if:`".into());
                }
                if has_coe {
                    return Err("Assert step must not define `continue-on-error:`".into());
                }
                return run_block.ok_or_else(|| "Assert step missing `run: |` body".into());
            }
            idx = j;
            continue;
        }
        idx += 1;
    }

    Err("missing `Assert klaw-gov rev and cache key pin literals` step in `governance` job".into())
}

fn run_gov_pin_assert_on_ci(
    tmp_dir: &Path,
    case_name: &str,
    script: &str,
    ci_content: &str,
) -> std::process::Output {
    let case_root = tmp_dir.join(case_name);
    let wf_dir = case_root.join(".github/workflows");
    fs::create_dir_all(&wf_dir).expect("create case workflow dir");
    fs::write(wf_dir.join("ci.yml"), ci_content).expect("write case ci.yml");
    let script_path = case_root.join("assert_gov_pin.sh");
    fs::write(&script_path, script).expect("write assert script");
    std::process::Command::new("bash")
        .arg(&script_path)
        .current_dir(&case_root)
        .output()
        .expect("execute bash for gov pin assertion")
}

#[test]
fn inv10_gov_pin_literal_assertion_gate_positive_and_negative_controls() {
    let real_root = workspace_root();
    let ci_path = real_root.join(".github/workflows/ci.yml");
    let ci_original = fs::read_to_string(&ci_path).expect("read ci.yml");

    let script = extract_gov_pin_assert_script(&ci_original)
        .expect("extract governance pin assertion step from ci.yml");

    let tmp_base =
        std::env::temp_dir().join(format!("klaw_ingest_gov_pin_inv10_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_base);
    fs::create_dir_all(&tmp_base).expect("create temp base");

    // Syntax check via `bash -n`
    let syntax_script = tmp_base.join("syntax_check.sh");
    fs::write(&syntax_script, &script).unwrap();
    let syntax_out = std::process::Command::new("bash")
        .arg("-n")
        .arg(&syntax_script)
        .output()
        .expect("run bash -n");
    assert!(
        syntax_out.status.success(),
        "governance pin assertion script failed `bash -n`: {}",
        String::from_utf8_lossy(&syntax_out.stderr)
    );

    // 1. Positive controls: unmodified ci.yml + semantically identical quoted/commented key (A7, A8)
    let pos0 = run_gov_pin_assert_on_ci(&tmp_base, "P0_baseline", &script, &ci_original);
    assert!(
        pos0.status.success(),
        "P0 unmodified ci.yml failed assertion: stdout={} stderr={}",
        String::from_utf8_lossy(&pos0.stdout),
        String::from_utf8_lossy(&pos0.stderr)
    );
    let pos0_stdout = String::from_utf8_lossy(&pos0.stdout);
    assert!(
        pos0_stdout.contains(
            "klaw-gov pin literals OK: rev=279ada60fc04653824f82a2191eab00d3f2f5e2d cache_key=klaw-gov-279ada60fc04"
        ),
        "unexpected P0 stdout: {pos0_stdout}"
    );

    let gov_key_line = "          key: klaw-gov-279ada60fc04";
    let install_step_block = "      - name: Install klaw-gov\n        run: cargo install --locked --force --git https://github.com/klaw-lean4/klaw-spec --rev 279ada60fc04653824f82a2191eab00d3f2f5e2d klaw-gov";
    let install_run_line = "        run: cargo install --locked --force --git https://github.com/klaw-lean4/klaw-spec --rev 279ada60fc04653824f82a2191eab00d3f2f5e2d klaw-gov";
    let gov_cache_block = "      - uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2\n        with:\n          key: klaw-gov-279ada60fc04";
    let check_cache_line = "      - uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2\n      - name: Run check script";
    let gov_job_header = "  governance:\n    runs-on: ubuntu-latest\n";
    let check_job_header = "  check:\n    runs-on: ubuntu-latest\n";
    let assert_name_line = "      - name: Assert klaw-gov rev and cache key pin literals";
    let gov_checkout_block = "      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1\n        with:\n          fetch-depth: 0\n          persist-credentials: false";
    let top_perm_jobs = "permissions:\n  contents: read\n\njobs:\n";

    assert!(
        ci_original.contains(gov_key_line),
        "missing gov_key_line anchor"
    );
    assert!(
        ci_original.contains(install_step_block),
        "missing install_step_block anchor"
    );
    assert!(
        ci_original.contains(gov_cache_block),
        "missing gov_cache_block anchor"
    );
    assert!(
        ci_original.contains(check_cache_line),
        "missing check_cache_line anchor"
    );
    for anchor in [
        gov_job_header,
        check_job_header,
        assert_name_line,
        gov_checkout_block,
        top_perm_jobs,
    ] {
        assert!(ci_original.contains(anchor), "missing anchor {anchor:?}");
    }

    for (pname, pmut) in [
        (
            "A7_quoted_key_equivalent",
            ci_original.replacen(gov_key_line, "          key: \"klaw-gov-279ada60fc04\"", 1),
        ),
        (
            "A8_inline_comment_key_equivalent",
            ci_original.replacen(
                gov_key_line,
                "          key: klaw-gov-279ada60fc04 # pinned to spec v2.0.0",
                1,
            ),
        ),
    ] {
        assert_ne!(pmut, ci_original, "{pname} did not mutate ci.yml");
        let out = run_gov_pin_assert_on_ci(&tmp_base, pname, &script, &pmut);
        assert!(
            out.status.success(),
            "positive equivalent {pname} unexpectedly failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. Negative controls (47 cases: M1..M10, A1..A19, validNB-3 N1b/N2b/N3/N4/N5/N6/N7b/N9/N10/N11/N12b/N13/N14/N15/N16/N17/N19/N20/N21)
    // Every negative case MUST run the live extracted `script` against the mutated `ci.yml`
    // (or mutated script for M5) so that weakening G1 (`actual_key != expected_key`) or
    // G2 (`install_run.strip() != want_install`) in `ci.yml` causes `cargo test` to FAIL (KILLED).
    let neg_cases: Vec<(&str, String, Option<String>)> = vec![
        (
            "M1_rev_drift",
            ci_original.replacen(
                install_run_line,
                &install_run_line.replacen(
                    "--rev 279ada60fc04653824f82a2191eab00d3f2f5e2d",
                    "--rev 9282098749295653824f82a2191eab00d3f2f5e2",
                    1,
                ),
                1,
            ),
            None,
        ),
        (
            "M2_cache_key_drift",
            ci_original.replacen(gov_key_line, "          key: klaw-gov-928209874929", 1),
            None,
        ),
        (
            "M3_rev_to_branch",
            ci_original.replacen(
                install_run_line,
                &install_run_line.replacen(
                    "--rev 279ada60fc04653824f82a2191eab00d3f2f5e2d",
                    "--branch develop",
                    1,
                ),
                1,
            ),
            None,
        ),
        (
            "M4_key_line_deleted",
            ci_original.replacen(
                "        with:\n          key: klaw-gov-279ada60fc04\n",
                "",
                1,
            ),
            None,
        ),
        (
            "M5_expected_key_prefix_mismatch",
            ci_original.clone(),
            Some(script.replacen(
                "expected_key='klaw-gov-279ada60fc04'",
                "expected_key='klaw-gov-928209874929'",
                1,
            )),
        ),
        (
            "M6_install_duplicated",
            ci_original.replacen(
                install_step_block,
                &format!("{install_step_block}\n{install_step_block}"),
                1,
            ),
            None,
        ),
        (
            "M7_install_deleted",
            ci_original.replacen(&format!("{install_step_block}\n"), "", 1),
            None,
        ),
        (
            "M8_repo_drift",
            ci_original.replacen(
                install_run_line,
                &install_run_line.replacen("klaw-lean4/klaw-spec", "klaw-lean4/klaw-other", 1),
                1,
            ),
            None,
        ),
        (
            "M9_key_duplicated",
            ci_original.replacen(
                gov_key_line,
                &format!("{gov_key_line}\n{gov_key_line}"),
                1,
            ),
            None,
        ),
        (
            "M10_key_prefix_changed_non_gov",
            ci_original.replacen(gov_key_line, "          key: rust-gov-stale", 1),
            None,
        ),
        (
            "A1_drop_locked_and_force",
            ci_original.replacen(
                install_run_line,
                &install_run_line.replacen("cargo install --locked --force ", "cargo install ", 1),
                1,
            ),
            None,
        ),
        (
            "A2a_inline_chain_other_rev",
            ci_original.replacen(
                install_run_line,
                &format!(
                    "{install_run_line} && cargo install --locked --force --git https://github.com/klaw-lean4/klaw-spec --rev 9282098749295653824f82a2191eab00d3f2f5e2 klaw-gov"
                ),
                1,
            ),
            None,
        ),
        (
            "A2b_inline_chain_mutable_branch",
            ci_original.replacen(
                install_run_line,
                &format!(
                    "{install_run_line} && cargo install --git https://github.com/klaw-lean4/klaw-spec --branch develop klaw-gov"
                ),
                1,
            ),
            None,
        ),
        (
            "A3_if_false_plus_block_scalar_install",
            ci_original.replacen(
                install_step_block,
                &format!(
                    "      - name: Install klaw-gov\n        if: false\n{install_run_line}\n      - name: Reinstall mutable\n        run: |\n          cargo install --git https://github.com/klaw-lean4/klaw-spec --branch develop klaw-gov"
                ),
                1,
            ),
            None,
        ),
        (
            "A3b_install_if_false_only",
            ci_original.replacen(
                install_step_block,
                &format!("      - name: Install klaw-gov\n        if: false\n{install_run_line}"),
                1,
            ),
            None,
        ),
        (
            "A4_unanchored_git_url_spoof",
            ci_original.replacen(
                install_run_line,
                &install_run_line.replacen(
                    "klaw-lean4/klaw-spec",
                    "klaw-lean4/klaw-spec-fork",
                    1,
                ),
                1,
            ),
            None,
        ),
        (
            "A5_cross_job_cache_key_spoof",
            ci_original
                .replacen(gov_key_line, "          key: stale-gov-cache", 1)
                .replacen(
                    check_cache_line,
                    "      - uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2\n        with:\n          key: klaw-gov-279ada60fc04\n      - name: Run check script",
                    1,
                ),
            None,
        ),
        (
            "A6_second_unprefixed_cache_step",
            ci_original.replacen(
                gov_cache_block,
                &format!(
                    "{gov_cache_block}\n      - uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2\n        with:\n          key: stale-extra-cache"
                ),
                1,
            ),
            None,
        ),
        (
            "A9_arg_reorder",
            ci_original.replacen(
                install_run_line,
                "        run: cargo install klaw-gov --locked --force --git https://github.com/klaw-lean4/klaw-spec --rev 279ada60fc04653824f82a2191eab00d3f2f5e2d",
                1,
            ),
            None,
        ),
        (
            "A11_commented_pin_plus_unpinned",
            ci_original.replacen(
                install_run_line,
                &format!(
                    "        # {install_run_line}\n        run: cargo install --git https://github.com/klaw-lean4/klaw-spec --branch develop klaw-gov"
                ),
                1,
            ),
            None,
        ),
        (
            "A12_restore_keys_spoof",
            ci_original.replacen(
                gov_key_line,
                "          key: klaw-gov-279ada60fc04\n          restore-keys: klaw-gov-",
                1,
            ),
            None,
        ),
        (
            "A13_assert_step_renamed_or_tampered",
            ci_original.replacen(
                "      - name: Assert klaw-gov rev and cache key pin literals",
                "      - name: Tampered assert step name",
                1,
            ),
            None,
        ),
        (
            "A14_assert_or_cache_continue_on_error",
            ci_original.replacen(
                gov_cache_block,
                &format!("      - uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2\n        continue-on-error: true\n        with:\n          key: klaw-gov-279ada60fc04"),
                1,
            ),
            None,
        ),
        (
            "A15_duplicate_with_block_on_cache",
            ci_original.replacen(
                gov_cache_block,
                "      - uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2\n        with:\n          key: klaw-gov-279ada60fc04\n        with:\n          save-if: true",
                1,
            ),
            None,
        ),
        (
            "A16_flow_with_mapping_on_cache",
            ci_original.replacen(
                gov_cache_block,
                "      - uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2\n        with: { key: klaw-gov-279ada60fc04, env: { Key: sneaky } }",
                1,
            ),
            None,
        ),
        (
            "A17_conflicting_second_gov_install_rev",
            ci_original.replacen(
                install_step_block,
                &format!(
                    "{install_step_block}\n      - name: Install klaw-gov alt\n        run: cargo install --locked --force --git https://github.com/klaw-lean4/klaw-spec --rev 0123456789abcdef0123456789abcdef01234567 klaw-gov"
                ),
                1,
            ),
            None,
        ),
        (
            "A18_install_moved_to_check_job",
            ci_original
                .replacen(&format!("{install_step_block}\n"), "", 1)
                .replacen(
                    check_cache_line,
                    &format!(
                        "      - uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2\n{install_step_block}\n      - name: Run check script"
                    ),
                    1,
                ),
            None,
        ),
        (
            "A19_duplicate_gov_cache_key_in_check_job",
            ci_original.replacen(
                check_cache_line,
                "      - uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2\n        with:\n          key: klaw-gov-279ada60fc04\n      - name: Run check script",
                1,
            ),
            None,
        ),
        (
            "N3_governance_job_if_false",
            ci_original.replacen(
                gov_job_header,
                "  governance:\n    if: false\n    runs-on: ubuntu-latest\n",
                1,
            ),
            None,
        ),
        (
            "N4_governance_job_continue_on_error",
            ci_original.replacen(
                gov_job_header,
                "  governance:\n    continue-on-error: true\n    runs-on: ubuntu-latest\n",
                1,
            ),
            None,
        ),
        (
            "N13_governance_job_defaults_shell",
            ci_original.replacen(
                gov_job_header,
                "  governance:\n    defaults:\n      run:\n        shell: \"true {0}\"\n    runs-on: ubuntu-latest\n",
                1,
            ),
            None,
        ),
        (
            "N16_governance_job_env_path",
            ci_original.replacen(
                gov_job_header,
                "  governance:\n    env:\n      PATH: /tmp/evil\n    runs-on: ubuntu-latest\n",
                1,
            ),
            None,
        ),
        (
            "N17_check_job_if_false",
            ci_original.replacen(
                check_job_header,
                "  check:\n    if: false\n    runs-on: ubuntu-latest\n",
                1,
            ),
            None,
        ),
        (
            "N20_governance_self_hosted_runner",
            ci_original.replacen(
                gov_job_header,
                "  governance:\n    runs-on: self-hosted\n",
                1,
            ),
            None,
        ),
        (
            "N7b_workflow_defaults_shell",
            ci_original.replacen(
                top_perm_jobs,
                "permissions:\n  contents: read\n\ndefaults:\n  run:\n    shell: \"true {0}\"\n\njobs:\n",
                1,
            ),
            None,
        ),
        (
            "N1b_assert_step_custom_shell",
            ci_original.replacen(
                assert_name_line,
                &format!("{assert_name_line}\n        shell: \"true {{0}}\""),
                1,
            ),
            None,
        ),
        (
            "N2b_install_step_custom_shell",
            ci_original.replacen(
                install_step_block,
                &format!(
                    "      - name: Install klaw-gov\n        shell: \"true {{0}}\"\n{install_run_line}"
                ),
                1,
            ),
            None,
        ),
        (
            "N12b_cache_step_custom_shell",
            ci_original.replacen(
                gov_cache_block,
                "      - uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0 # v2\n        shell: \"true {0}\"\n        with:\n          key: klaw-gov-279ada60fc04",
                1,
            ),
            None,
        ),
        (
            "N11_assert_step_env_path",
            ci_original.replacen(
                assert_name_line,
                &format!("{assert_name_line}\n        env:\n          PATH: /tmp/evil"),
                1,
            ),
            None,
        ),
        (
            "N10_install_step_env_cargo_home",
            ci_original.replacen(
                install_step_block,
                &format!(
                    "      - name: Install klaw-gov\n        env:\n          CARGO_HOME: /tmp/evil\n{install_run_line}"
                ),
                1,
            ),
            None,
        ),
        (
            "N19_install_step_working_directory",
            ci_original.replacen(
                install_step_block,
                &format!(
                    "      - name: Install klaw-gov\n        working-directory: /tmp\n{install_run_line}"
                ),
                1,
            ),
            None,
        ),
        (
            "N5_cache_shared_key",
            ci_original.replacen(
                gov_key_line,
                &format!("{gov_key_line}\n          shared-key: stale-shared"),
                1,
            ),
            None,
        ),
        (
            "N6_cache_prefix_key",
            ci_original.replacen(
                gov_key_line,
                &format!("{gov_key_line}\n          prefix-key: stale-prefix"),
                1,
            ),
            None,
        ),
        (
            "N14_cache_lookup_only",
            ci_original.replacen(
                gov_key_line,
                &format!("{gov_key_line}\n          lookup-only: true"),
                1,
            ),
            None,
        ),
        (
            "N9_extra_cache_restore_after_install",
            ci_original.replacen(
                install_step_block,
                &format!(
                    "{install_step_block}\n      - uses: actions/cache@0123456789abcdef0123456789abcdef01234567\n        with:\n          path: ~/.cargo/bin\n          key: stale-restore-cache"
                ),
                1,
            ),
            None,
        ),
        (
            "N15_governance_checkout_ref_override",
            ci_original.replacen(
                gov_checkout_block,
                &format!("{gov_checkout_block}\n          ref: develop"),
                1,
            ),
            None,
        ),
        (
            "N21_extra_job",
            format!(
                "{ci_original}  extra:\n    runs-on: ubuntu-latest\n    steps:\n      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1\n"
            ),
            None,
        ),
    ];

    assert_eq!(neg_cases.len(), 47, "expected 47 negative controls");

    for (label, mutated_ci, custom_script) in &neg_cases {
        let run_script = custom_script.as_deref().unwrap_or(&script);
        if custom_script.is_none() {
            assert_ne!(
                mutated_ci, &ci_original,
                "negative control `{label}` failed to mutate ci.yml"
            );
        } else {
            assert_ne!(
                run_script, script,
                "negative control `{label}` failed to mutate assertion script"
            );
        }
        let out = run_gov_pin_assert_on_ci(&tmp_base, label, run_script, mutated_ci);
        assert!(
            !out.status.success(),
            "negative control `{label}` unexpectedly PASSED (rc=0)! stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let _ = fs::remove_dir_all(&tmp_base);
}
