//! Exercise cell planning with a private PATH containing only a fake Terragrunt.
#![cfg(unix)]

use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use tempfile::TempDir;

struct Fixture {
    _tmp: TempDir,
    dir: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let fake = dir.join("terragrunt");
        // `excluded` exits cleanly without a plan, like a unit whose exclude block fired.
        fs::write(
            &fake,
            r#"#!/bin/sh
set -eu
unit=${PWD##*/}
echo "$unit: $*" >> "$TEST_DIR/calls"
case "$*" in
  "render "*)
    echo 'private-render' >&2
    if [ -f "$TEST_DIR/bundle/ok/plan.bin" ] && [ -f "$TEST_DIR/drift" ]; then
      echo '{"inputs":{"token":"new-secret"}}'
    else
      echo '{"inputs":{"token":"old-secret"}}'
    fi ;;
  *"--filter ./ -- plan "*)
    echo "private log of $unit"
    [ "$unit" != broken ] || exit 1
    [ "$unit" != excluded ] || exit 0
    for arg; do case "$arg" in -out=*) echo plan > "${arg#-out=}" ;; esac; done ;;
  *"show -json"*)
    echo "run_cmd noise"
    /bin/cat "$TEST_DIR/plan.json" ;;
  *"show -no-color"*)
    if [ -f "$TEST_DIR/replace" ]; then echo replaced > "$TEST_DIR/bundle/ok/plan.bin"; fi
    echo "run_cmd noise"
    echo "  ~ members = old -> new" ;;
  *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(fake, fs::Permissions::from_mode(0o700)).unwrap();
        for unit in ["ok", "broken", "excluded"] {
            fs::create_dir_all(dir.join("root").join(unit)).unwrap();
            fs::write(dir.join("root").join(unit).join("terragrunt.hcl"), "").unwrap();
        }
        let change = |key: &str, actions: Value| {
            json!({
                "address": format!("x.user[\"{key}\"]"),
                "index": key,
                "change": {"actions": actions, "before": {"password": "hunter2"}, "after": null}
            })
        };
        let plan = json!({
            "format_version": "1.2",
            "resource_changes": [
                change("alice", json!(["delete"])),
                change("bob", json!(["delete", "create"])),
                change("carol", json!(["no-op"])),
            ],
            "output_changes": {"url": {"actions": ["update"], "before": "hunter2", "after": "hunter3"}}
        });
        fs::write(dir.join("plan.json"), format!("{plan}\n")).unwrap();
        Self {
            _tmp: tmp,
            dir,
        }
    }

    fn plan(&self, cell: Value, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_terragrunt-dag"))
            .current_dir(&self.dir)
            .env("PATH", &self.dir)
            .env("TEST_DIR", &self.dir)
            .args(["plan", "root", "--bundle", "bundle", "--cell", &cell.to_string()])
            .args(args)
            .output()
            .unwrap()
    }
}

fn batch(units: &[&str]) -> Value {
    let units: Vec<_> = units.iter().map(|unit| json!({"working-directory": unit})).collect();
    json!({"name": "batch", "layer": 0, "units": units})
}

fn rows(output: &Output) -> Vec<Value> {
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    result["units"].as_array().unwrap().clone()
}

#[test]
fn a_failed_unit_does_not_stop_the_cell_and_a_skipped_one_does_not_fail_it() {
    let fixture = Fixture::new();
    let output = fixture.plan(batch(&["broken", "excluded", "ok", "missing"]), &[]);
    assert!(!output.status.success());
    let rows = rows(&output);
    let statuses: Vec<_> = rows.iter().map(|row| row["status"].as_str().unwrap()).collect();
    assert_eq!(statuses, ["failed", "skipped", "changed", "failed"]);

    let clean = Fixture::new().plan(batch(&["excluded", "ok"]), &[]);
    assert!(clean.status.success(), "{}", String::from_utf8_lossy(&clean.stderr));
}

#[test]
fn stdout_carries_counts_and_addresses_but_no_values_keys_or_logs() {
    let fixture = Fixture::new();
    let output = fixture.plan(json!({"working-directory": "ok", "dependencies": []}), &[]);
    let row = &rows(&output)[0];
    assert_eq!(row["text"], "- x.user[*]\n-/+ x.user[*]\n~ output.url");
    assert_eq!((&row["create"], &row["update"], &row["destroy"]), (&json!(1), &json!(0), &json!(2)));
    let stdout = String::from_utf8_lossy(&output.stdout);
    for private in ["alice", "bob", "carol", "hunter", "private log", "noise"] {
        assert!(!stdout.contains(private), "{private} leaked: {stdout}");
    }
    assert!(String::from_utf8_lossy(&output.stderr).contains("private log of ok"));

    // The readable plan is for private storage, in the layout seal-plans reads.
    let bundle = fixture.dir.join("bundle");
    assert_eq!(fs::metadata(&bundle).unwrap().permissions().mode() & 0o777, 0o700);
    assert!(bundle.join("ok/plan.bin").is_file());
    assert_eq!(fs::read_to_string(bundle.join("ok/plan.txt")).unwrap(), "  ~ members = old -> new\n");
}

#[test]
fn instance_keys_are_opt_in() {
    let output = Fixture::new().plan(batch(&["ok"]), &["--show-instance-keys"]);
    assert_eq!(rows(&output)[0]["text"], "- x.user[\"alice\"]\n-/+ x.user[\"bob\"]\n~ output.url");
}

#[test]
fn unsafe_cells_and_leftover_plans_run_nothing() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.dir.join("bundle/excluded")).unwrap();
    fs::write(fixture.dir.join("bundle/excluded/plan.bin"), "stale").unwrap();
    for cell in [
        batch(&["ok", "../ok"]),
        batch(&["/etc"]),
        batch(&["ok", "ok"]),
        batch(&["ok", "excluded"]),
        json!({"name": "no units"}),
    ] {
        let output = fixture.plan(cell, &[]);
        assert!(!output.status.success() && output.stdout.is_empty());
    }
    for flag in ["--filter", "--exclude", "--base-dir"] {
        assert!(!fixture.plan(batch(&["ok"]), &[flag, "root"]).status.success());
    }
    assert!(!fixture.dir.join("calls").exists());
}

#[test]
fn placeholder_succeeds_without_running_terragrunt() {
    let fixture = Fixture::new();
    let output = fixture.plan(json!({"name": "no-units", "working-directory": "", "skip": true}), &[]);
    assert!(output.status.success());
    assert!(rows(&output).is_empty());
    assert!(!fixture.dir.join("calls").exists());
}

#[test]
fn invalid_capture_never_produces_a_sealable_input_stamp() {
    for mode in ["drift", "replace", "missing", "override"] {
        let fixture = Fixture::new();
        fs::write(fixture.dir.join(mode), "").unwrap();
        let value = if mode == "override" {
            "overridden-secret"
        } else {
            "old-secret"
        };
        if mode != "missing" {
            let plan = json!({"format_version":"1.0", "variables":{"token":{"value":value}}});
            fs::write(fixture.dir.join("plan.json"), plan.to_string()).unwrap();
        }
        let output = fixture.plan(batch(&["ok"]), &["--capture-inputs"]);
        assert!(!output.status.success(), "{mode}");
        assert_eq!(rows(&output)[0]["status"], "failed");
        assert!(!fixture.dir.join("bundle/ok/inputs.json").exists());
        for hidden in ["secret", "private-render"] {
            assert!(!format!("{output:?}").contains(hidden));
        }
    }
}
