//! Exercise matrix selection and packing through the public command line.

use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

/// base <- app (stack unit), plus three independent units.
fn tree() -> TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let unit = |dir: &str, extra: &str| {
        let dir = tmp.path().join(dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("terragrunt.hcl"), format!("terraform {{\n  source = \"tfr:///m\"\n}}\n{extra}")).unwrap();
    };
    unit("base", "");
    unit(
        ".terragrunt-stack/web/.terragrunt-stack/app",
        "dependency \"base\" {\n  config_path = \"../../../../base\"\n}\n",
    );
    for name in ["x", "y", "z"] {
        unit(name, "");
    }
    tmp
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_terragrunt-dag")).arg(root).args(args).output().unwrap()
}

fn matrix(root: &Path, args: &[&str]) -> Vec<Value> {
    let output = run(root, &[&["--format", "gha"], args].concat());
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let matrix: Value = serde_json::from_slice(&output.stdout).unwrap();
    matrix["include"].as_array().unwrap().clone()
}

fn labels(entries: &[Value]) -> Vec<&str> {
    entries.iter().map(|entry| entry["label"].as_str().unwrap()).collect()
}

#[test]
fn repeated_filters_select_more_and_excludes_win() {
    let tree = tree();
    let entries = matrix(tree.path(), &["--filter", "x", "--filter", "y", "--filter", "z", "--exclude", "y"]);
    assert_eq!(labels(&entries), ["x", "z"]);

    let json = run(tree.path(), &["--exclude", "?", "--exclude", "base"]);
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["projects"].as_array().unwrap().len(), 1);
}

#[test]
fn excluding_a_prerequisite_is_intentional_under_strict() {
    let tree = tree();
    let entries = matrix(tree.path(), &["--strict", "--exclude", "base"]);
    let app = entries.iter().find(|entry| entry["label"] == "web/app").unwrap();
    assert_eq!(app["layer"], 0);
    assert_eq!(app["name"], ".terragrunt-stack_web_.terragrunt-stack_app");
}

#[test]
fn an_excluded_change_still_selects_its_dependents() {
    let tree = tree();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .current_dir(tree.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap()
            .status;
        assert!(status.success());
    };
    git(&["init", "-q"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "base"]);
    git(&["tag", "base-ref"]);
    let path = tree.path().join("base/terragrunt.hcl");
    fs::write(&path, fs::read_to_string(&path).unwrap() + "inputs = {}\n").unwrap();
    git(&["commit", "-qam", "change"]);

    let changed = ["--base-ref", "base-ref", "--gha-filter-unchanged", "--gha-empty-entry", "--exclude", "base"];
    assert_eq!(labels(&matrix(tree.path(), &changed)), ["web/app"]);

    // Only units the diff selected count as excluded, so x, y and z do not.
    let all = matrix(tree.path(), &[&changed[..], &["--exclude", "**/app", "--exclude", "x"]].concat());
    assert_eq!((all.len(), &all[0]["skip"], &all[0]["excluded"]), (1, &json!(true), &json!(2)));
}

#[test]
fn flat_packs_across_layers_within_the_job_limit() {
    let tree = tree();
    let sizes = |args: &[&str]| -> Vec<usize> {
        let entries = matrix(tree.path(), &[&["--flat"], args].concat());
        assert!(entries.iter().all(|entry| entry["layer"] == 0));
        entries.iter().map(|entry| entry["units"].as_array().unwrap().len()).collect()
    };
    assert_eq!(sizes(&["--max-jobs", "2"]), [3, 2]);
    assert_eq!(sizes(&["--units-per-job", "4", "--max-jobs", "200"]), [4, 1]);
    // The shape depends on the flags, never on how many units a change selects.
    assert_eq!(sizes(&["--max-jobs", "200"]), [1, 1, 1, 1, 1]);

    let single = matrix(tree.path(), &["--flat", "--max-layers", "1"]);
    assert_eq!(single.len(), 5);
    assert!(single.iter().all(|entry| entry["working-directory"].is_string() && entry.get("dependencies").is_none()));
    assert!(!run(tree.path(), &["--format", "gha", "--max-jobs", "2"]).status.success());
}

#[test]
fn placeholder_is_opt_in_and_keeps_the_entry_shape() {
    let tree = tree();
    assert!(matrix(tree.path(), &["--filter", "none"]).is_empty());
    let entry = &matrix(tree.path(), &["--filter", "none", "--gha-empty-entry"])[0];
    assert_eq!(
        (&entry["skip"], &entry["excluded"], &entry["working-directory"]),
        (&json!(true), &json!(0), &json!(""))
    );
    let batched = &matrix(tree.path(), &["--filter", "none", "--gha-empty-entry", "--units-per-job", "2"])[0];
    assert_eq!(batched["units"], json!([]));
    assert_eq!(matrix(tree.path(), &["--filter", "x", "--gha-empty-entry"])[0]["skip"], false);
    assert!(matrix(tree.path(), &["--filter", "x"])[0].get("skip").is_none());
}
