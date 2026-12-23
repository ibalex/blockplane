// Stamps the commit into `bp --version`: BP_COMMIT if set (scripts/vm.sh passes it,
// since the VM copy has no .git), else `git rev-parse`, else nothing.
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=BP_COMMIT");
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/refs/heads");
    let commit = std::env::var("BP_COMMIT")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let out = Command::new("git")
                .args(["rev-parse", "--short", "HEAD"])
                .output()
                .ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        });
    let v = env!("CARGO_PKG_VERSION");
    let full = match commit {
        Some(c) => format!("{v} ({c})"),
        None => v.to_string(),
    };
    println!("cargo:rustc-env=BP_VERSION={full}");
}
