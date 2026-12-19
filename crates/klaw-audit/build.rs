#[path = "../buildsig.rs"]
mod buildsig;

use std::path::Path;

fn main() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_else(|_| ".".into());
    let hash = buildsig::compute_crate_code_sem_hash(Path::new(&manifest_dir));
    println!("cargo:rustc-env=KLAW_AUDIT_CODE_SEM_HASH={hash}");
}
