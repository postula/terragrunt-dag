//! Exercise Git change detection from nested stack declarations through the GHA matrix.

use std::fs;
use std::process::{Command, Output};

const ROOT: &str = r#"
locals {
  size = 1
}
stack "group" {
  source = "${get_repo_root()}/stacks/group"
  path   = "group"
  values = {
    size   = local.size
    region = "west"
    root   = "${get_repo_root()}/data"
  }
}
"#;

const CHILD: &str = r#"
unit "store" {
  source = "../../modules/store"
  path   = "store"
  values = {
    config = jsonencode({ size = values.size })
    region = values.region
  }
}
unit "app" {
  source = "../../modules/app"
  path   = "app"
  values = { region = values.region }
}
unit "other" {
  source = "../../modules/other"
  path   = "other"
  values = { paths = [values.root] }
}
"#;

struct Repo(tempfile::TempDir);

impl Repo {
    fn new(root: &str) -> Self {
        let repo = Self(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "--initial-branch=fixture"]);
        repo.write("live/terragrunt.stack.hcl", root);
        repo.write("stacks/group/terragrunt.stack.hcl", CHILD);
        repo.write(
            "modules/app/terragrunt.hcl",
            "dependency \"store\" {\n config_path = \"../store\"\n}\ninputs = { region = values.region }\n",
        );
        repo.write("modules/other/terragrunt.hcl", "include {\n path = \"${get_repo_root()}/common.hcl\"\n}\n");
        repo.write("modules/store/main.tf", "");
        repo.write("common.hcl", "");
        repo.commit();
        repo.git(&["branch", "base"]);
        repo
    }

    fn git(&self, args: &[&str]) -> Vec<u8> {
        let output = Command::new("git")
            .current_dir(self.0.path())
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        output.stdout
    }

    fn write(&self, name: &str, content: &str) {
        let file = self.0.path().join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }

    fn commit(&self) {
        self.git(&["add", "."]);
        self.git(&["commit", "-qm", "fixture"]);
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_terragrunt-dag"))
            .current_dir(self.0.path())
            .args(["live", "--format", "gha", "--base-ref", "base"])
            .args(args)
            .output()
            .unwrap()
    }

    fn check(&self, args: &[&str], expected: &[&str]) -> String {
        let output = self.run(args);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        let matrix: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let mut changed: Vec<_> = matrix["include"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["changed"] == true)
            .map(|row| row["working-directory"].as_str().unwrap().rsplit('/').next().unwrap())
            .collect();
        changed.sort();
        assert_eq!(changed, expected, "{stderr}\n{matrix}");
        stderr
    }
}

const COMPARE: &str = "--compare-stack-values";
const DIRECT: &str = "--cascade-dependencies=false";
const ALL: &[&str] = &["app", "other", "store"];

#[test]
fn single_input_preserves_default_and_cascade_and_uses_merge_base() {
    let repo = Repo::new(ROOT);
    repo.git(&["checkout", "-qb", "topic"]);
    repo.write("live/terragrunt.stack.hcl", &ROOT.replace("size = 1", "size = 2"));
    repo.commit();
    repo.git(&["checkout", "-q", "base"]);
    repo.write("live/terragrunt.stack.hcl", &ROOT.replace("west", "east"));
    repo.commit();
    repo.git(&["checkout", "-q", "topic"]);
    let index = fs::read(repo.0.path().join(".git/index")).unwrap();
    repo.check(&[], ALL);
    repo.check(&[COMPARE, DIRECT], &["store"]);
    repo.check(&[COMPARE, "--gha-filter-unchanged"], &["app", "store"]);
    assert_eq!(index, fs::read(repo.0.path().join(".git/index")).unwrap());
}

#[test]
fn shared_values_and_comment_only_edits() {
    let repo = Repo::new(ROOT);
    repo.write("live/terragrunt.stack.hcl", &format!("# comment\n{ROOT}"));
    repo.commit();
    repo.check(&[COMPARE], &[]);
    repo.write("live/terragrunt.stack.hcl", &ROOT.replace("west", "east"));
    repo.commit();
    repo.check(&[COMPARE, DIRECT], &["app", "store"]);
}

#[test]
fn new_leaf_and_source_switch_are_changes_even_with_equal_values() {
    let repo = Repo::new(ROOT);
    let child = CHILD.replace("modules/store", "modules/replacement");
    repo.write(
        "stacks/group/terragrunt.stack.hcl",
        &format!("{child}\nunit \"new\" {{\n source = \"../../modules/app\"\n path = \"new\"\n}}\n"),
    );
    repo.commit();
    repo.check(&[COMPARE, DIRECT], &["new", "store"]);
}

#[test]
fn independent_file_watches_still_apply() {
    let repo = Repo::new(ROOT);
    repo.write("live/terragrunt.stack.hcl", &format!("# comment\n{ROOT}"));
    repo.write("modules/store/nested/résumé.tf", "# new");
    repo.write("common.hcl", "# new");
    repo.commit();
    repo.check(&[COMPARE, DIRECT], &["other", "store"]);
    repo.write("live/.terragrunt-stack/group/.terragrunt-stack/app/extra.txt", "new");
    repo.commit();
    repo.check(&[COMPARE, DIRECT], ALL);
}

#[test]
fn broken_base_or_unresolved_values_never_narrow_selection() {
    for base in ["stack {", &ROOT.replace("local.size", "local.missing"), &ROOT.replace("local.size", "file(\"x\")")] {
        let repo = Repo::new(base);
        repo.write("live/terragrunt.stack.hcl", ROOT);
        repo.commit();
        assert!(repo.check(&[COMPARE], ALL).contains("treating all units as changed"));
    }
    let repo = Repo::new(ROOT);
    repo.write("stacks/group/terragrunt.stack.hcl", &CHILD.replace("values.size", "values.missing"));
    repo.commit();
    assert!(repo.check(&[COMPARE], ALL).contains("treating all units as changed"));
    assert!(!repo.run(&[COMPARE, "--strict"]).status.success());
}

#[test]
fn missing_base_selects_all_and_unreadable_head_fails() {
    let repo = Repo::new(ROOT);
    repo.git(&["branch", "-D", "base"]);
    assert!(repo.check(&[COMPARE], ALL).contains("treating all units as changed"));
    repo.write("live/terragrunt.stack.hcl", "stack {");
    let output = repo.run(&[COMPARE]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot enumerate HEAD"));
}

#[test]
fn dirty_checkout_cannot_mask_a_committed_change() {
    let repo = Repo::new(ROOT);
    repo.write("live/terragrunt.stack.hcl", &ROOT.replace("size = 1", "size = 2"));
    repo.commit();
    repo.write("live/terragrunt.stack.hcl", ROOT);
    assert!(repo.check(&[COMPARE], ALL).contains("tracked files differ from HEAD"));
}

#[test]
fn comparison_requires_gha_and_a_base_ref() {
    for args in [vec![".", "--format", "gha", COMPARE], vec![".", "--base-ref", "HEAD", COMPARE]] {
        let output = Command::new(env!("CARGO_BIN_EXE_terragrunt-dag")).args(args).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(COMPARE));
    }
}

#[test]
fn new_stack_with_identical_inputs_is_selected_by_directory() {
    let repo = Repo::new(ROOT);
    let sibling = ROOT.split_once("stack ").unwrap().1.replace("\"group\"", "\"second\"");
    repo.write("live/terragrunt.stack.hcl", &format!("{ROOT}\nstack {sibling}"));
    repo.commit();
    let output = repo.run(&[COMPARE, DIRECT, "--gha-filter-unchanged"]);
    assert!(output.status.success());
    let matrix: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = matrix["include"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|row| row["working-directory"].as_str().unwrap().contains("/second/")));
}

#[test]
fn ordinary_units_use_their_own_watches() {
    let repo = Repo::new(ROOT);
    repo.write("live/plain/terragrunt.hcl", "terraform {\n source = \".\"\n}\n");
    repo.write("live/terragrunt.stack.hcl", &format!("# comment\n{ROOT}"));
    repo.commit();
    repo.check(&[COMPARE], &["plain"]);
}

#[test]
fn unmodeled_settings_cannot_silently_hide_changes() {
    let repo = Repo::new(ROOT);
    repo.write("live/terragrunt.stack.hcl", &ROOT.replace("  source =", "  extra_setting = true\n  source ="));
    repo.commit();
    assert!(repo.check(&[COMPARE], ALL).contains("treating all units as changed"));
}

fn shared_map(store: &str, app: &str, other: &str, common: &str) -> Repo {
    let repo = Repo::new(ROOT);
    let child = ["store", "app", "other"]
        .map(|name| {
            format!(
                r#"
unit "{name}" {{
  path = "{name}"
  source = "../../modules/{name}"
  values = {{
    services = {{
      store = {{ size = values.size, logs = false }}
      app = {{ size = 1 }}
    }}
    region = values.region
  }}
}}
"#
            )
        })
        .join("");
    repo.write("stacks/group/terragrunt.stack.hcl", &child);
    for (name, body) in [("store", store), ("app", app), ("other", other)] {
        repo.write(&format!("modules/{name}/terragrunt.hcl"), body);
    }
    repo.write("common.hcl", common);
    repo.commit();
    repo.git(&["branch", "-f", "base"]);
    repo.write("live/terragrunt.stack.hcl", &ROOT.replace("size = 1", "size = 2"));
    repo.commit();
    repo
}

#[test]
fn shared_map_only_selects_readers_and_their_dependents() {
    let repo = shared_map(
        r#"inputs = { size = values["services"].store["size"] }"#,
        r#"dependency "store" {
  config_path = "../store"
}
inputs = { size = values.services.app.size }"#,
        r#"inputs = { enabled = values.services.store.logs }"#,
        "",
    );
    repo.check(&[], ALL);
    repo.check(&[COMPARE, DIRECT], &["store"]);
    repo.check(&[COMPARE], &["app", "store"]);
    repo.write("modules/other/main.tf", "# source edit");
    repo.commit();
    repo.check(&[COMPARE, DIRECT], &["other", "store"]);
}

#[test]
fn includes_templates_and_literal_lookup_defaults_contribute_reads() {
    let repo = shared_map(
        r#"include "common" {
  path = find_in_parent_folders("common.hcl")
}"#,
        r#"inputs = { n = lookup(values.services, "app", values.services.store.size) }"#,
        r#"inputs = { n = lookup(values.services.store, "logs", false), region = lookup(values, "region", null) }"#,
        r#"generate "example" {
  contents = <<EOF
%{ if values.services.store.size > 1 }large%{ endif }
EOF
}"#,
    );
    repo.check(&[COMPARE, DIRECT], &["app", "store"]);
}

#[test]
fn read_configs_are_followed_and_unresolved_references_stay_broad() {
    let repo = shared_map(
        r#"locals {
  data = read_terragrunt_config("${get_repo_root()}/common.hcl")
}"#,
        r#"include "unknown" {
  path = local.unknown
}"#,
        r#"locals {
  forwarded = read_terragrunt_config("terragrunt.values.hcl")
}"#,
        r#"inputs = { region = values.region }"#,
    );
    repo.check(&[COMPARE, DIRECT], &["app", "other"]);
}

#[test]
fn dynamic_keys_and_whole_object_exports_remain_conservative() {
    let repo = shared_map(
        "inputs = values",
        "inputs = { n = values.services[local.name].size }",
        r#"generate "all" {
  contents = "${jsonencode(values)}"
}"#,
        "",
    );
    repo.check(&[COMPARE, DIRECT], ALL);
}

#[test]
fn adding_a_previously_missing_key_is_distinct_from_null() {
    let repo = shared_map(
        "inputs = { n = try(values.services.store.new, null) }",
        "inputs = { region = values.region }",
        "# values.services.store.size in a comment\ninputs = { constant = \"values.services.store.size\" }",
        "",
    );
    repo.check(&[COMPARE], &[]);
    let path = "stacks/group/terragrunt.stack.hcl";
    let child = fs::read_to_string(repo.0.path().join(path)).unwrap();
    repo.write(path, &child.replace("logs = false", "logs = false, new = null"));
    repo.commit();
    repo.check(&[COMPARE], &["store"]);
}

#[test]
fn shared_include_exporting_the_generated_values_file_keeps_every_recipient() {
    let include = r#"include "common" {
  path = find_in_parent_folders("common.hcl")
}
inputs = { region = values.region }"#;
    let repo = shared_map(
        include,
        include,
        include,
        r#"locals {
  all = read_terragrunt_config("terragrunt.values.hcl")
}
generate "settings" {
  contents = jsonencode(local.all)
}"#,
    );
    repo.check(&[COMPARE, DIRECT], ALL);
}

#[test]
fn subtree_reads_splats_and_opaque_reads_do_not_hide_changes() {
    let repo = shared_map(
        "inputs = values.services.store",
        "inputs = { services = values.services[*] }",
        r#"inputs = { raw = file("terragrunt.values.hcl") }"#,
        "",
    );
    repo.check(&[COMPARE, DIRECT], ALL);
}

#[test]
fn all_branches_and_nested_expressions_count_as_reads() {
    let repo = shared_map(
        "inputs = { n = false ? values.services.store.size : 0 }",
        r#"inputs = { sizes = [for i in [1] : "${i}=${values.services.store.size}"] }"#,
        r#"inputs = { (tostring(values.services.store.size)) = true }"#,
        "",
    );
    repo.check(&[COMPARE, DIRECT], ALL);
}

fn chart_repo() -> Repo {
    let repo = Repo::new("");
    repo.write(
        "live/service/terragrunt.hcl",
        r#"terraform {
  source = "${get_repo_root()}//modules/service"
}"#,
    );
    repo.write(
        "modules/service/main.tf",
        r#"module "nested" {
  source = "../release"
}
resource "helm_release" "remote" {
  repository = "https://example.com"
  chart = "remote"
}
# chart = "${path.module}/../../charts/other"
"#,
    );
    repo.write(
        "modules/release/main.tf",
        r#"resource "helm_release" "app" {
  chart = "${path.module}/../../charts/web.v2"
}
module "cycle" {
  source = "../service"
}"#,
    );
    repo.write(
        "live/consumer/terragrunt.hcl",
        r#"terraform {
  source = "."
}
dependency "service" {
  config_path = "../service"
}"#,
    );
    repo.write(
        "live/input/terragrunt.hcl",
        r#"terraform {
  source = "."
}
inputs = { releases = [{ location = "../../charts/web.v2" }] }"#,
    );
    repo.write(
        "live/other/terragrunt.hcl",
        r#"terraform {
  source = "."
}
inputs = { location = "${get_repo_root()}/charts/other" }"#,
    );
    repo.write("charts/web.v2/Chart.yaml", "name: web\nversion: 1.0.0\n");
    repo.write("charts/web.v2/templates/deployment.yaml", "# original");
    repo.write("charts/other/Chart.yaml", "name: other\nversion: 1.0.0\n");
    repo.write("charts/other/values.yaml", "enabled: true\n");
    repo.commit();
    repo.git(&["branch", "-f", "base"]);
    repo
}

#[test]
fn sibling_chart_template_changes_select_only_consumers_and_dependents() {
    let repo = chart_repo();
    repo.write("charts/web.v2/templates/deployment.yaml", "# changed");
    repo.commit();
    for args in [vec![DIRECT], vec![DIRECT, COMPARE]] {
        repo.check(&args, &["input", "service"]);
    }
    repo.check(&["--gha-filter-unchanged"], &["consumer", "input", "service"]);
    repo.check(&[COMPARE], &["consumer", "input", "service"]);
}

#[test]
fn deleted_chart_and_renamed_templates_are_still_watched() {
    let repo = chart_repo();
    repo.git(&["mv", "charts/web.v2/templates/deployment.yaml", "elsewhere.yaml"]);
    repo.commit();
    repo.check(&[DIRECT], &["input", "service"]);
    repo.git(&["branch", "-f", "base"]);
    repo.git(&["rm", "-qr", "charts/web.v2"]);
    repo.commit();
    repo.check(&[DIRECT], &["input", "service"]);
    repo.check(&[DIRECT, COMPARE], &["input", "service"]);
}

#[test]
fn chart_root_files_and_ci_globs_work_outside_the_scan_root() {
    let repo = chart_repo();
    repo.write("charts/other/values.yaml", "enabled: false\n");
    repo.commit();
    repo.check(&[], &["other"]);
    for format in ["atlantis", "digger"] {
        let out = Command::new(env!("CARGO_BIN_EXE_terragrunt-dag"))
            .current_dir(repo.0.path())
            .args(["live", "--format", format])
            .output()
            .unwrap();
        assert!(out.status.success());
        let yaml = String::from_utf8(out.stdout).unwrap();
        assert!(yaml.contains("../../charts/web.v2/**/*"), "{yaml}");
        assert!(!yaml.contains("charts/web.v2/**/*/"), "{yaml}");
    }
}

#[test]
fn stack_units_watch_local_chart_sources_and_bound_input_paths() {
    let repo = Repo::new(
        r#"
unit "direct" {
  source = "../modules/direct"
  path = "direct"
}
unit "bound" {
  source = "../modules/bound"
  path = "bound"
  values = { directory = "${get_repo_root()}/charts/one" }
}
unit "sibling" {
  source = "../modules/bound"
  path = "sibling"
  values = { directory = "${get_repo_root()}/charts/two" }
}
"#,
    );
    repo.write(
        "modules/direct/main.tf",
        r#"resource "helm_release" "direct" {
  chart = "../../charts/one"
}"#,
    );
    repo.write(
        "modules/bound/terragrunt.hcl",
        r#"terraform {
  source = "."
}
inputs = { directory = values.directory }"#,
    );
    for name in ["one", "two"] {
        repo.write(&format!("charts/{name}/Chart.yaml"), "version: 1.0.0\n");
    }
    repo.commit();
    repo.git(&["branch", "-f", "base"]);
    repo.write("charts/one/templates/éxample.tpl", "new");
    repo.commit();
    repo.check(&[DIRECT], &["bound", "direct"]);
    repo.check(&[COMPARE, DIRECT], &["bound", "direct"]);
}

#[test]
fn relative_input_can_be_consumed_from_the_terraform_module() {
    let repo = chart_repo();
    repo.write(
        "live/nested/adapter/terragrunt.hcl",
        r#"terraform {
  source = "../../../modules/adapter"
}
inputs = { directory = "../../charts/other" }"#,
    );
    repo.write(
        "modules/adapter/main.tf",
        r#"resource "helm_release" "chart" {
  chart = var.directory
}"#,
    );
    repo.write("modules/service/remote/Chart.yaml", "name: remote");
    repo.commit();
    repo.git(&["branch", "-f", "base"]);
    repo.write("charts/other/values.yaml", "edited");
    repo.commit();
    repo.check(&[DIRECT], &["adapter", "other"]);
}
