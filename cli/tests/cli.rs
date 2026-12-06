//! The command-line contract other programs rely on: exit codes, JSON mode, `describe`.
//! Runs the real binary; uses the lopdf backend so no PDFium install is needed.

use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Output};

fn bin() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_pdfmedic"));
    // Keep the environment from changing results.
    c.env_remove("PADDLE_VL_URL").env_remove("PDFMEDIC_MESSAGE_FORMAT").env_remove("PDFIUM_LIB_DIR");
    c
}

fn run(args: &[&str]) -> Output {
    bin().args(args).output().unwrap()
}

fn testdata(name: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../testdata").join(name).display().to_string()
}

fn json(o: &Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("stdout is not one JSON object ({e}): {}", String::from_utf8_lossy(&o.stdout)))
}

#[test]
fn version_and_help_exit_zero() {
    let v = run(&["--version"]);
    assert_eq!(v.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&v.stdout).starts_with("pdfmedic "));
    let h = run(&["--help"]);
    assert_eq!(h.status.code(), Some(0));
    let t = String::from_utf8_lossy(&h.stdout);
    assert!(t.contains("EXIT CODES") && t.contains("EXAMPLES") && t.contains("ENVIRONMENT"));
}

#[test]
fn usage_errors_exit_2_and_json_mode_reports_them_on_stdout() {
    assert_eq!(run(&["run", "x.pdf", "--bogus"]).status.code(), Some(2));
    assert_eq!(run(&["run", "x.pdf", "--backend", "nope"]).status.code(), Some(2));
    let o = run(&["run", "x.pdf", "--bogus", "--message-format", "json"]);
    assert_eq!(o.status.code(), Some(2));
    let j = json(&o);
    assert_eq!(j["ok"], false);
    assert_eq!(j["error"]["kind"], "usage");
    assert_eq!(j["error"]["exit_code"], 2);
}

#[test]
fn bad_input_exits_3() {
    let o = run(&["run", "/definitely/not/here.pdf", "--message-format", "json"]);
    assert_eq!(o.status.code(), Some(3));
    assert_eq!(json(&o)["error"]["kind"], "input");
    let txt = std::env::temp_dir().join("pdfmedic-test-notpdf.txt");
    std::fs::write(&txt, "hello").unwrap();
    assert_eq!(run(&["run", txt.to_str().unwrap()]).status.code(), Some(3));
}

#[test]
fn vl_engine_without_url_is_a_usage_error() {
    let o = run(&["run", &testdata("mixed.pdf"), "--ocr-engine", "vl", "--backend", "lopdf"]);
    assert_eq!(o.status.code(), Some(2), "{}", String::from_utf8_lossy(&o.stderr));
}

#[test]
fn run_json_mode_prints_one_result_object_and_writes_files() {
    let out = std::env::temp_dir().join(format!("pdfmedic-test-{}", std::process::id()));
    let o = run(&[
        "run", &testdata("mixed.pdf"), "--backend", "lopdf", "--out", out.to_str().unwrap(),
        "--message-format", "json", "--quiet",
    ]);
    assert_eq!(o.status.code(), Some(0), "{}", String::from_utf8_lossy(&o.stderr));
    let j = json(&o);
    assert_eq!(j["ok"], true);
    assert_eq!(j["command"], "run");
    assert!(j["pages"].as_u64().unwrap() > 0);
    for p in j["outputs"].as_array().unwrap() {
        assert!(PathBuf::from(p.as_str().unwrap()).exists());
    }
    assert!(o.stderr.is_empty(), "--quiet must silence stderr: {}", String::from_utf8_lossy(&o.stderr));
    std::fs::remove_dir_all(out).ok();
}

#[test]
fn describe_lists_every_command_option_and_exit_code() {
    let o = run(&["describe"]);
    assert_eq!(o.status.code(), Some(0));
    let d = json(&o);
    assert_eq!(d["schema_version"], 1);
    let cmds: Vec<&str> = d["commands"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    for want in ["run", "profile", "doctor", "describe", "completions", "man", "bench"] {
        assert!(cmds.contains(&want), "missing command {want}: {cmds:?}");
    }
    assert!(!cmds.contains(&"bench-one"), "internal commands stay hidden");
    let runc = d["commands"].as_array().unwrap().iter().find(|c| c["name"] == "run").unwrap();
    let opt = |id: &str| runc["arguments"].as_array().unwrap().iter().find(|a| a["id"] == id).unwrap().clone();
    assert_eq!(opt("pdf")["kind"], "positional");
    assert_eq!(opt("pdf")["required"], true);
    assert_eq!(opt("ocr_engine")["type"], "enum");
    assert!(opt("ocr_engine")["values"].as_array().unwrap().iter().any(|v| v == "vl-layout"));
    assert_eq!(opt("dpi")["type"], "number");
    assert_eq!(opt("max_dim")["type"], "integer");
    assert_eq!(opt("vl_url")["env"], "PADDLE_VL_URL");
    assert_eq!(opt("vl_api_key")["secret"], true);
    assert_eq!(opt("format")["default"], serde_json::json!(["json", "md"]));
    assert_eq!(opt("ocr")["kind"], "flag");
    let codes: Vec<i64> = d["exit_codes"].as_array().unwrap().iter().map(|c| c["code"].as_i64().unwrap()).collect();
    assert_eq!(codes, vec![0, 1, 2, 3, 4, 5]);
}

#[test]
fn completions_and_man_pages_render() {
    let c = run(&["completions", "bash"]);
    assert_eq!(c.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&c.stdout).contains("pdfmedic"));
    let m = run(&["man", "run"]);
    assert_eq!(m.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&m.stdout).contains(".TH"));
    assert_eq!(run(&["man", "nope"]).status.code(), Some(2));
}

#[test]
fn doctor_reports_missing_pdfium_with_exit_4() {
    let o = bin()
        .args(["doctor", "--message-format", "json"])
        .env("PDFIUM_LIB_DIR", "/definitely/not/here")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(4));
    let j = json(&o);
    assert_eq!(j["ok"], false);
    assert_eq!(j["report"]["pdfium"]["ok"], false);
}

#[test]
fn committed_cli_description_is_current() {
    // Regenerate with scripts/gen_docs.sh. The version string carries the git revision, so skip it.
    let strip = |mut v: Value| {
        v.as_object_mut().unwrap().remove("version");
        v
    };
    let live = strip(json(&run(&["describe"])));
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../docs/cli.json");
    let committed: Value = serde_json::from_str(&std::fs::read_to_string(path).expect("docs/cli.json")).unwrap();
    assert_eq!(live, strip(committed), "docs/cli.json is stale: run scripts/gen_docs.sh");
}
