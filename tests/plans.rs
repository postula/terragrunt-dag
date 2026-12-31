//! Exercise plan promotion with a private PATH containing only a fake Terragrunt.
#![cfg(unix)]

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

struct Fixture {
    _tmp: TempDir,
    dir: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        fs::create_dir(dir.join("claims")).unwrap();
        let fake = dir.join("terragrunt");
        fs::write(
            &fake,
            r#"#!/bin/sh
set -eu
unit=${PWD##*/}
case "$*" in
  "render "*)
    [ "$unit" != d ] || exit 3
    echo 'private render diagnostics' >&2
    if [ "$unit" = b ] && [ -f "$TEST_DIR/changed" ]; then
      case "$(/bin/cat "$TEST_DIR/changed")" in
        changed) echo '{"inputs":{"token":"private-new"}}' ;;
        missing) echo '{"inputs":{}}' ;;
        unreadable) echo 'private render output'; exit 1 ;;
        invalid) echo '{"inputs":null}' ;;
        malformed) echo 'private render output' ;;
      esac
    else
      echo '{"inputs":{"token":"private-old"}}'
    fi
    exit 0 ;;
  *"-- plan "*)
    for arg; do case "$arg" in -out=*) printf 'plan-%s' "$unit" > "${arg#-out=}" ;; esac; done
    exit 0 ;;
  *"show -json "*)
    echo '{"format_version":"1.0","variables":{"token":{"value":"private-old"}}}'
    exit 0 ;;
  *"show -no-color "*) exit 0 ;;
esac
echo "$unit" >> "$TEST_DIR/calls"
[ "$#" = 5 ] && [ "$1 $2 $3 $4" = "run --no-auto-retry -- apply" ] || exit 2
[ -f "$TEST_DIR/claims/$DIGEST.jsonl" ]
[ "$(/bin/cat "$5")" = "plan-$unit" ]
if [ "$unit" = d ] && [ -n "${MUTATE:-}" ]; then echo "$MUTATE" > "$TEST_DIR/changed"; fi
if [ "$unit" = d ] && [ -n "${REPLACE:-}" ]; then echo replaced > "$TEST_DIR/bundle/a/plan.bin"; fi
if [ "$unit" = "${FAIL:-}" ]; then
  echo 'private output'
  echo 'private state' >&2
  exit 1
fi
"#,
        )
        .unwrap();
        fs::set_permissions(fake, fs::Permissions::from_mode(0o700)).unwrap();
        for unit in ["a", "b", "c", "d"] {
            let path = dir.join("bundle").join(unit);
            fs::create_dir_all(&path).unwrap();
            if unit == "d" {
                fs::write(path.join("plan.bin"), "plan-d").unwrap();
            }
            let root = dir.join("root").join(unit);
            fs::create_dir_all(&root).unwrap();
            fs::copy(
                format!("tests/fixtures/processor/cascade/diamond/{unit}/terragrunt.hcl"),
                root.join("terragrunt.hcl"),
            )
            .unwrap();
        }
        let units = ["a", "b", "c"].map(|u| serde_json::json!({"working-directory": u}));
        let cell = serde_json::json!({"units": units});
        let plan = Command::new(env!("CARGO_BIN_EXE_terragrunt-dag"))
            .current_dir(&dir)
            .env("PATH", &dir)
            .env("TEST_DIR", &dir)
            .args(["plan", "root", "--bundle", "bundle", "--capture-inputs", "--cell", &cell.to_string()])
            .output()
            .unwrap();
        assert!(plan.status.success(), "{plan:?}");
        assert!(!format!("{plan:?}").contains("private"));
        Self {
            _tmp: tmp,
            dir,
        }
    }

    fn command(&self, action: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_terragrunt-dag"));
        cmd.current_dir(&self.dir)
            .env("PATH", &self.dir)
            .env("TEST_DIR", &self.dir)
            .env_remove("FAIL")
            .env_remove("MUTATE")
            .env_remove("REPLACE")
            .args([action, "root", "--bundle", "bundle", "--revision", "source", "--tree", "tree", "--target", "test"]);
        cmd
    }

    fn seal(&self) -> String {
        let output = self.command("seal-plans").args(["--ttl-seconds", "600"]).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn apply(&self, digest: &str) -> Command {
        let mut cmd = self.command("apply-plans");
        cmd.env("DIGEST", digest).args(["--digest", digest, "--claims", "claims"]);
        cmd
    }

    fn rejected(&self, cmd: &mut Command) {
        let output = cmd.output().unwrap();
        assert!(!output.status.success());
        assert!(!self.dir.join("calls").exists());
        assert_eq!(fs::read_dir(self.dir.join("claims")).unwrap().count(), 0);
    }

    fn change_manifest(&self, key: &str, value: Value) -> String {
        let path = self.dir.join("bundle/manifest.json");
        let mut data: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        data[key] = value;
        let bytes = serde_json::to_vec(&data).unwrap();
        fs::write(path, &bytes).unwrap();
        Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
    }
}

fn events(output: &Output) -> Vec<(String, String)> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| {
            let row: Value = serde_json::from_str(line).unwrap();
            (row["unit"].as_str().unwrap().to_owned(), row["status"].as_str().unwrap().to_owned())
        })
        .collect()
}

#[test]
fn concurrent_consumers_run_the_reviewed_bytes_only_once() {
    let fixture = Fixture::new();
    let digest = fixture.seal();
    let children: Vec<_> =
        (0..4).map(|_| fixture.apply(&digest).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()).collect();
    let outputs: Vec<_> = children.into_iter().map(|child| child.wait_with_output().unwrap()).collect();
    assert_eq!(outputs.iter().filter(|o| o.status.success()).count(), 1, "{outputs:?}");
    assert_eq!(fs::read_to_string(fixture.dir.join("calls")).unwrap(), "d\nb\nc\na\n");
    for rejected in outputs.iter().filter(|o| !o.status.success()) {
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("already claimed"));
    }
    assert_eq!(events(outputs.iter().find(|o| o.status.success()).unwrap()).len(), 8);
}

#[test]
fn partial_failure_blocks_dependents_preserves_logs_and_consumes_approval() {
    let fixture = Fixture::new();
    let digest = fixture.seal();
    let output = fixture.apply(&digest).env("FAIL", "b").output().unwrap();
    assert!(!output.status.success());
    assert_eq!(fs::read_to_string(fixture.dir.join("calls")).unwrap(), "d\nb\nc\n");
    let rows = events(&output);
    assert_eq!(rows[3], ("b".into(), "failed".into()));
    assert_eq!(rows[5], ("c".into(), "applied".into()));
    assert_eq!(rows[6], ("a".into(), "blocked".into()));
    assert!(!format!("{output:?}").contains("private state"));
    assert!(!format!("{output:?}").contains("private output"));
    let log = fixture.dir.join(format!("claims/{digest}.1.log"));
    assert_eq!(fs::metadata(&log).unwrap().permissions().mode() & 0o077, 0);
    assert_eq!(fs::read_to_string(log).unwrap(), "private output\nprivate state\n");
    assert_eq!(fs::read(fixture.dir.join(format!("claims/{digest}.jsonl"))).unwrap(), output.stdout);
    let replay = fixture.apply(&digest).output().unwrap();
    assert!(!replay.status.success());
    assert!(String::from_utf8_lossy(&replay.stderr).contains("already claimed"));
    assert_eq!(fs::read_to_string(fixture.dir.join("calls")).unwrap(), "d\nb\nc\n");
}

#[test]
fn report_consumes_the_claim_journal_without_private_logs() {
    let fixture = Fixture::new();
    let digest = fixture.seal();
    let output = fixture.apply(&digest).env("FAIL", "b").output().unwrap();
    assert!(!output.status.success());
    let journal = fs::File::open(fixture.dir.join(format!("claims/{digest}.jsonl"))).unwrap();
    let rendered = Command::new(env!("CARGO_BIN_EXE_terragrunt-dag"))
        .args(["report", "--journal", "--expected", "4"])
        .stdin(journal)
        .output()
        .unwrap();
    assert!(rendered.status.success(), "{rendered:?}");
    let report: Value = serde_json::from_slice(&rendered.stdout).unwrap();
    assert_eq!(report["ok"], false);
    assert!(report["summary"].as_str().unwrap().contains("2 applied · 1 failed · 0 interrupted · 1 blocked"));
    assert!(!report.to_string().contains("private"));
}

#[test]
fn verify_every_unit_before_claim_even_if_only_the_last_was_modified() {
    let fixture = Fixture::new();
    let digest = fixture.seal();
    fixture.rejected(&mut fixture.apply(&"0".repeat(64)));
    fixture.rejected(fixture.apply(&digest).args(["--filter", "d"]));
    let plan = fixture.dir.join("bundle/a/plan.bin");
    fs::write(&plan, "new plan").unwrap();
    fixture.rejected(&mut fixture.apply(&digest));
    fs::remove_file(&plan).unwrap();
    fixture.rejected(&mut fixture.apply(&digest));
    fs::write(fixture.dir.join("other"), "plan-a").unwrap();
    symlink(fixture.dir.join("other"), plan).unwrap();
    fixture.rejected(&mut fixture.apply(&digest));
}

#[test]
fn even_an_approved_digest_requires_matching_context_and_valid_time() {
    for (field, value) in [
        ("tree", Value::from("other")),
        ("revision", Value::from("other")),
        ("target", Value::from("other")),
        ("version", Value::from(1)),
        ("created", Value::from(u64::MAX)),
        ("expires", Value::from(0)),
        ("units", serde_json::json!([])),
    ] {
        let fixture = Fixture::new();
        let original = fixture.seal();
        let digest = fixture.change_manifest(field, value);
        fixture.rejected(&mut fixture.apply(&original));
        fixture.rejected(&mut fixture.apply(&digest));
    }
}

#[test]
fn seal_rejects_empty_incomplete_and_cyclic_selections() {
    let fixture = Fixture::new();
    for filter in ["none", "a"] {
        fixture.rejected(fixture.command("seal-plans").args(["--ttl-seconds", "600", "--filter", filter]));
    }
    fs::write(fixture.dir.join("root/d/terragrunt.hcl"), "terraform {}\ndependency \"a\" { config_path = \"../a\" }\n")
        .unwrap();
    fixture.rejected(fixture.command("seal-plans").args(["--ttl-seconds", "600"]));
    assert!(!fixture.dir.join("bundle/manifest.json").exists());
}

#[test]
fn replacing_a_later_plan_after_claim_cannot_change_its_bytes() {
    let fixture = Fixture::new();
    let digest = fixture.seal();
    let output = fixture.apply(&digest).env("REPLACE", "1").output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(fs::read_to_string(fixture.dir.join("bundle/a/plan.bin")).unwrap(), "replaced\n");
}

#[test]
fn an_empty_claim_after_interruption_is_never_reclaimed() {
    let fixture = Fixture::new();
    let digest = fixture.seal();
    let journal = fixture.dir.join(format!("claims/{digest}.jsonl"));
    fs::write(&journal, []).unwrap();
    let output = fixture.apply(&digest).output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("already claimed"));
    assert!(!fixture.dir.join("calls").exists());
    assert_eq!(fs::metadata(journal).unwrap().len(), 0);
}

#[test]
fn failed_launch_blocks_all_descendants_and_keeps_the_claim() {
    let fixture = Fixture::new();
    let digest = fixture.seal();
    let output = fixture.apply(&digest).env("PATH", fixture.dir.join("empty")).output().unwrap();
    assert!(!output.status.success());
    let rows = events(&output);
    assert_eq!(rows[1], ("d".into(), "launch_failed".into()));
    assert_eq!(rows.iter().filter(|(_, s)| s == "blocked").count(), 3);
    assert!(!fixture.apply(&digest).output().unwrap().status.success());
    assert!(!fixture.dir.join("calls").exists());
}

#[test]
fn changed_dependencies_and_partial_discovery_fail_before_claim() {
    let fixture = Fixture::new();
    let digest = fixture.seal();
    let config = fixture.dir.join("root/a/terragrunt.hcl");
    fs::write(&config, "terraform {}\n").unwrap();
    fixture.rejected(&mut fixture.apply(&digest));
    fs::write(&config, "terraform {").unwrap();
    fixture.rejected(&mut fixture.apply(&digest));
}

#[test]
fn malformed_stack_or_unresolved_dependency_cannot_be_sealed_or_claimed() {
    let fixture = Fixture::new();
    let digest = fixture.seal();
    let stack = fixture.dir.join("root/terragrunt.stack.hcl");
    fs::write(&stack, "unit {").unwrap();
    fixture.rejected(&mut fixture.apply(&digest));
    fs::remove_file(stack).unwrap();
    fs::write(fixture.dir.join("root/d/terragrunt.hcl"), "terraform {}\ndependencies {\n paths = unknown(values)\n}")
        .unwrap();
    fixture.rejected(&mut fixture.apply(&digest));
    fs::remove_file(fixture.dir.join("bundle/manifest.json")).unwrap();
    fixture.rejected(fixture.command("seal-plans").args(["--ttl-seconds", "600"]));
    assert!(!fixture.dir.join("bundle/manifest.json").exists());
}

#[test]
fn verification_returns_the_manifest_and_leaves_the_approval_unclaimed() {
    let fixture = Fixture::new();
    let digest = fixture.seal();
    let verify = |digest: &str| {
        let mut cmd = fixture.command("verify-plans");
        cmd.args(["--digest", digest]);
        cmd
    };
    let output = verify(&digest).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let manifest: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(manifest["units"].as_array().unwrap().len(), 4);
    assert!(!fixture.dir.join("calls").exists());

    fixture.rejected(&mut verify(&"0".repeat(64)));
    fixture.rejected(verify(&digest).args(["--exclude", "a"]));
    fs::write(fixture.dir.join("bundle/b/plan.bin"), "tampered").unwrap();
    fixture.rejected(&mut verify(&digest));
    fs::write(fixture.dir.join("bundle/b/plan.bin"), "plan-b").unwrap();
    assert!(fixture.apply(&digest).output().unwrap().status.success());
}

#[test]
fn changed_or_unreadable_inputs_stop_only_the_affected_branch_and_consume_the_claim() {
    for mode in ["changed", "missing", "unreadable", "invalid", "malformed"] {
        let fixture = Fixture::new();
        let digest = fixture.seal();
        let output = fixture.apply(&digest).env("MUTATE", mode).output().unwrap();
        assert!(!output.status.success(), "{mode}");
        let rows = events(&output);
        assert_eq!(rows[2], ("b".into(), "replan_required".into()));
        assert_eq!(rows[4], ("c".into(), "applied".into()));
        assert_eq!(rows[5], ("a".into(), "blocked".into()));
        assert_eq!(fs::read_to_string(fixture.dir.join("calls")).unwrap(), "d\nc\n");
        for secret in ["private-old", "private-new", "private render"] {
            assert!(!format!("{output:?}").contains(secret));
        }
        assert!(!fixture.apply(&digest).output().unwrap().status.success());
        assert_eq!(fs::read_to_string(fixture.dir.join("calls")).unwrap(), "d\nc\n");
        let journal = fs::File::open(fixture.dir.join(format!("claims/{digest}.jsonl"))).unwrap();
        let report = Command::new(env!("CARGO_BIN_EXE_terragrunt-dag"))
            .args(["report", "--journal", "--expected", "4"])
            .stdin(journal)
            .output()
            .unwrap();
        assert!(report.status.success());
        let rendered: Value = serde_json::from_slice(&report.stdout).unwrap();
        assert_eq!(rendered["ok"], false);
        assert!(rendered["summary"].as_str().unwrap().contains("2 blocked"));
        assert!(rendered.to_string().contains("replan and review"));
        assert!(!rendered.to_string().contains("private"));
    }
}

#[test]
fn dependent_plans_must_have_a_matching_stamp_at_seal_only() {
    let fixture = Fixture::new();
    let stamp = fixture.dir.join("bundle/b/inputs.json");
    let original = fs::read(&stamp).unwrap();
    assert!(!String::from_utf8_lossy(&original).contains("private"));
    fs::remove_file(&stamp).unwrap();
    fixture.rejected(fixture.command("seal-plans").args(["--ttl-seconds", "600"]));
    symlink("../a/inputs.json", &stamp).unwrap();
    fixture.rejected(fixture.command("seal-plans").args(["--ttl-seconds", "600"]));
    fs::remove_file(&stamp).unwrap();
    fs::copy(fixture.dir.join("bundle/a/inputs.json"), &stamp).unwrap();
    fixture.rejected(fixture.command("seal-plans").args(["--ttl-seconds", "600"]));
    fs::write(&stamp, original).unwrap();
    let digest = fixture.seal();
    fs::remove_file(stamp).unwrap();
    let manifest = fs::read_to_string(fixture.dir.join("bundle/manifest.json")).unwrap();
    assert!(!manifest.contains("private"));
    assert!(fixture.apply(&digest).output().unwrap().status.success());
}

#[test]
fn a_manifest_cannot_omit_a_dependent_input_digest() {
    let fixture = Fixture::new();
    fixture.seal();
    let mut manifest: Value =
        serde_json::from_slice(&fs::read(fixture.dir.join("bundle/manifest.json")).unwrap()).unwrap();
    let mut units = manifest["units"].take();
    units[1].as_object_mut().unwrap().remove("inputs_sha256");
    let digest = fixture.change_manifest("units", units);
    fixture.rejected(&mut fixture.apply(&digest));
}
