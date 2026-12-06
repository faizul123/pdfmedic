//! Embeds the git revision in `--version` (falls back to "unknown" outside a git checkout).
fn main() {
    let rev = std::process::Command::new("git")
        .args(["rev-parse", "--short=9", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=PDFMEDIC_GIT_REV={rev}");
    println!("cargo:rerun-if-changed=../.git/HEAD");
}
