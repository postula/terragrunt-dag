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
    fn empty() -> Self {
        let repo = Self(tempfile::tempdir().unwrap());
        repo.git(&["init", "-q", "--initial-branch=fixture"]);
        repo
    }

    fn example(name: &str) -> Self {
        let repo = Self::empty();
        let example = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").join(name);
        for entry in walkdir::WalkDir::new(&example).into_iter().filter_entry(|e| {
            !matches!(e.file_name().to_str(), Some(".git" | ".terragrunt-stack" | ".terragrunt-cache" | ".terraform"))
        }) {
            let entry = entry.unwrap();
            if entry.file_type().is_file() {
                let relative = entry.path().strip_prefix(&example).unwrap();
                repo.write(relative.to_str().unwrap(), &fs::read_to_string(entry.path()).unwrap());
            }
        }
        repo.write(".gitignore", ".terragrunt-stack/\n");
        repo.commit();
        repo
    }

    fn new(root: &str) -> Self {
        let repo = Self::empty();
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

fn path_repo() -> Repo {
    let repo = Repo::new("");
    repo.write(
        "live/assets/terragrunt.hcl",
        r#"terraform {
  source = "${get_path_to_repo_root()}//modules/assets"
}
inputs = {
  plugins = [{ location = "../../shared/plugins.v2" }]
  policy = "${get_repo_root()}/shared/policy.json"
  metadata = jsondecode(file("${get_terragrunt_dir()}/../../shared/info"))
}"#,
    );
    repo.write(
        "modules/assets/main.tf",
        r#"module "renderer" {
  source = "./renderer"
}
locals {
  hash = filesha256("${path.module}/../../shared/sha")
  files = fileset("${path.module}/../../shared/specs", "*.yaml")
}"#,
    );
    repo.write(
        "modules/assets/renderer/main.tf",
        r#"resource "example" "service" {
  config = { data = templatefile("${path.root}/../../shared/config.tftpl", {}) }
  command = "${path.module}/../../../shared/start"
  marker = fileexists("NOTICE")
  blob = filebase64(abspath("../../shared/blob"))
}"#,
    );
    repo.write(
        "live/markers/terragrunt.hcl",
        r#"terraform {
  source = "."
}
include "shared" {
  path = "${get_repo_root()}/common.hcl"
}"#,
    );
    repo.write(
        "common.hcl",
        r#"locals {
  selected = mark_as_read("../../shared/special")
  configs = mark_glob_as_read("${get_repo_root()}/shared/rules/**/*.json")
  scoped = mark_glob_as_read("--terragrunt-boundary=../../shared", "../../shared/scoped/*.yaml")
}"#,
    );
    repo.write(
        "live/ignored/terragrunt.hcl",
        r#"terraform {
  source = "../../modules/ignored"
}
inputs = {
  url = "https://example.com/shared/policy.json"
  note = "see ../../shared/policy.json"
  label = "shared"
  outside = "../../../../outside"
}"#,
    );
    repo.write(
        "modules/ignored/main.tf",
        r#"module "remote" {
  source = "acme/service/cloud"
}
locals {
  image = "registry.example.com/owner/tool:latest"
  unknown = "${path.module}/${var.runtime}"
  # file("../../shared/policy.json")
}"#,
    );
    for f in [
        "shared/plugins.v2/a/extension",
        "shared/policy.json",
        "shared/info",
        "shared/sha",
        "shared/specs/a.yaml",
        "shared/specs/sub/b.yaml",
        "shared/config.tftpl",
        "shared/start",
        "modules/assets/NOTICE",
        "shared/blob",
        "shared/special",
        "shared/rules/team/rule.json",
        "modules/ignored/acme/service/cloud/manifest",
        "modules/ignored/unrelated",
        "live/ignored/shared/file",
        "shared/unrelated",
    ] {
        repo.write(f, "initial");
    }
    repo.commit();
    repo.git(&["branch", "-f", "base"]);
    repo
}

#[test]
fn terragrunt_inputs_and_terraform_functions_watch_files_and_directories() {
    let repo = path_repo();
    for file in [
        "shared/plugins.v2/a/extension",
        "shared/policy.json",
        "shared/info",
        "shared/sha",
        "shared/specs/a.yaml",
        "shared/config.tftpl",
        "shared/start",
        "modules/assets/NOTICE",
        "shared/blob",
        "modules/assets/renderer/main.tf",
    ] {
        repo.git(&["branch", "-f", "base"]);
        if file.ends_with(".tf") {
            let path = repo.0.path().join(file);
            repo.write(file, &format!("{}\n# edited", fs::read_to_string(path).unwrap()));
        } else {
            repo.write(file, "edited");
        }
        repo.commit();
        repo.check(&[DIRECT], &["assets"]);
    }
    repo.git(&["branch", "-f", "base"]);
    repo.git(&["rm", "-qr", "shared/plugins.v2", "shared/start"]);
    repo.commit();
    repo.check(&[COMPARE, DIRECT], &["assets"]);
}

#[test]
fn explicit_terragrunt_reads_honor_unit_relative_paths_and_globs() {
    let repo = path_repo();
    for file in [
        "shared/special",
        "shared/rules/team/rule.json",
        "shared/rules/new/team/brand-new.json",
        "shared/scoped/new.yaml",
    ] {
        repo.git(&["branch", "-f", "base"]);
        repo.write(file, "changed");
        repo.commit();
        repo.check(&[COMPARE], &["markers"]);
    }
}

#[test]
fn non_paths_registry_sources_and_nonmatching_files_do_not_trigger_units() {
    let repo = path_repo();
    for file in [
        "shared/unrelated",
        "shared/specs/sub/b.yaml",
        "shared/specs/notes.txt",
        "shared/rules/team/other.yaml",
        "shared/rules/top.json",
        "shared/scoped/deep/other.yaml",
    ] {
        repo.write(file, "changed");
    }
    repo.commit();
    repo.check(&[], &[]);
    repo.check(&[COMPARE], &[]);
    let out = Command::new(env!("CARGO_BIN_EXE_terragrunt-dag"))
        .current_dir(repo.0.path())
        .args(["live", "--format", "json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let json = String::from_utf8(out.stdout).unwrap();
    assert!(!json.contains("acme/service/cloud"), "{json}");
    assert!(!json.contains("modules/ignored/**/*"), "{json}");
    assert!(!json.contains("outside"), "{json}");
    assert!(!json.contains("example.com"), "{json}");
}

#[test]
fn extensionless_files_are_exact_watches_in_ci_outputs() {
    let repo = path_repo();
    for format in ["atlantis", "digger"] {
        let out = Command::new(env!("CARGO_BIN_EXE_terragrunt-dag"))
            .current_dir(repo.0.path())
            .args(["live", "--format", format])
            .output()
            .unwrap();
        assert!(out.status.success());
        let yaml = String::from_utf8(out.stdout).unwrap();
        assert!(yaml.contains("../../shared/start"), "{yaml}");
        assert!(!yaml.contains("../../shared/start/"), "{yaml}");
        assert!(yaml.contains("../../shared/plugins.v2/**/*"), "{yaml}");
    }
}

#[test]
fn shared_modules_watch_only_the_paths_passed_to_each_unit() {
    let repo = Repo::new(
        r#"
unit "first" {
  source = "../modules/config"
  path = "first"
  values = { assets = { policies = ["${get_repo_root()}/shared/first.json"] } }
}
unit "second" {
  source = "../modules/config"
  path = "second"
  values = { assets = { policies = ["${get_repo_root()}/shared/second.json"] } }
}
"#,
    );
    repo.write("modules/config/terragrunt.hcl", "terraform {\n source = \".\"\n}\ninputs = values\n");
    repo.write("shared/first.json", "{}");
    repo.write("shared/second.json", "{}");
    repo.commit();
    repo.git(&["branch", "-f", "base"]);
    repo.write("shared/second.json", "[]");
    repo.commit();
    repo.check(&[DIRECT], &["second"]);
    repo.check(&[DIRECT, COMPARE], &["second"]);
}

#[test]
fn local_paths_example_selects_only_consumers_and_dependents() {
    let repo = Repo::example("local-paths");

    for (path, direct, cascade) in [
        ("charts/web/templates/configmap.yaml", &["web"][..], &["checks", "web"][..]),
        ("policies/web.json", &["web"], &["checks", "web"]),
        ("policies/other.json", &[], &[]),
        ("shared/checks/health.json", &["checks"], &["checks"]),
        ("shared/checks/notes.txt", &[], &[]),
        ("shared/worker/settings.yaml", &["worker"], &["worker"]),
        ("shared/worker/nested/new.yaml", &["worker"], &["worker"]),
    ] {
        repo.git(&["branch", "-f", "base"]);
        let mut contents = fs::read_to_string(repo.0.path().join(path)).unwrap_or_default();
        contents.push('\n');
        repo.write(path, &contents);
        repo.commit();
        repo.check(&[DIRECT], direct);
        repo.check(&["--gha-filter-unchanged"], cascade);
    }
}

#[test]
fn nested_values_keep_literal_edges_when_an_unrelated_input_fails() {
    let repo = Repo::new(ROOT);
    repo.write(
        "stacks/group/terragrunt.stack.hcl",
        &CHILD.replace(
            "values = { region = values.region }",
            r#"values = merge({ links = { db = "../store" } }, { label = values.region, runtime = values.unknown })"#,
        ),
    );
    repo.write("modules/app/terragrunt.hcl", "dependencies {\n paths = [values.links.db]\n}");
    repo.commit();
    repo.git(&["branch", "-f", "base"]);
    repo.write("modules/store/main.tf", "# changed");
    repo.commit();
    repo.check(&[DIRECT], &["store"]);
    repo.check(&[], &["app", "store"]);
    assert!(!repo.run(&["--strict"]).status.success());
    assert!(repo.check(&[COMPARE], ALL).contains("treating all units as changed"));
}

#[test]
fn computed_dependency_lists_and_interpolated_relative_paths_preserve_order() {
    let repo = Repo::new(ROOT);
    repo.write(
        "stacks/group/terragrunt.stack.hcl",
        &CHILD.replace(
            "values = { region = values.region }",
            r#"values = { name = "store", links = { db = "../store" } }"#,
        ),
    );
    for paths in [
        r#"compact([try(values.links.db, ""), try(values.missing, ""), null])"#,
        r#"["../${values.name}"]"#,
        r#"compact(["../${values.name}"])"#,
    ] {
        repo.write("modules/app/terragrunt.hcl", &format!("dependencies {{\n paths = {paths}\n}}"));
        repo.commit();
        repo.git(&["branch", "-f", "base"]);
        repo.write("modules/store/main.tf", &format!("# {paths}"));
        repo.commit();
        repo.check(&["--strict"], &["app", "store"]);
    }
    repo.write(
        "modules/app/terragrunt.hcl",
        r#"dependencies {
  paths = compact([try(values.unknown, "")])
}"#,
    );
    assert!(repo.run(&["--strict"]).status.success());
    repo.write("modules/app/terragrunt.hcl", "dependencies {\n paths = unsupported(values.links)\n}");
    assert!(!repo.run(&["--strict"]).status.success());
}

#[test]
fn duplicate_object_keys_keep_the_last_value_and_dependencies() {
    let repo =
        Repo::new(&ROOT.replace(
            "size = 1",
            r#"size = { groups = { "key" = 2, "key" = 3 }, limit = 0, limit = 4, limit = 1 }.limit"#,
        ));
    repo.write("live/terragrunt.stack.hcl", ROOT);
    repo.commit();
    repo.check(&[COMPARE, "--strict"], &[]);
    repo.git(&["branch", "-f", "base"]);
    repo.write("live/terragrunt.stack.hcl", &ROOT.replace("size = 1", "size = { limit = 1, limit = 2 }.limit"));
    repo.commit();
    repo.check(&[COMPARE, "--strict"], &["app", "store"]);
}

#[test]
fn malformed_stack_cannot_emit_a_flat_matrix_or_strict_graph() {
    let repo = Repo::new("locals {\n size = 1\n size = 2\n}");
    repo.write("live/.terragrunt-stack/app/terragrunt.hcl", "terraform {\n source = \".\"\n}");
    for flags in [&[][..], &["--strict"], &[COMPARE]] {
        let output = repo.run(flags);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
}

const GENERATED: &str = "--generated-values";
const GENERATED_BASE: &str = "--generated-base";
const GROUP: &str = "live/.terragrunt-stack/group";
const GENERATED_APP: &str = "live/.terragrunt-stack/group/.terragrunt-stack/app/terragrunt.values.hcl";

fn runtime_stack() -> Repo {
    let repo = Repo::example("generated-values");
    repo.git(&["branch", "base"]);
    repo
}

fn materialize(repo: &Repo, name: &str) {
    for (source, target) in [
        ("stacks/group/terragrunt.stack.hcl", "terragrunt.stack.hcl"),
        ("modules/app/terragrunt.hcl", ".terragrunt-stack/app/terragrunt.hcl"),
        ("modules/other/terragrunt.hcl", ".terragrunt-stack/other/terragrunt.hcl"),
        ("modules/store/terragrunt.hcl", ".terragrunt-stack/store/terragrunt.hcl"),
    ] {
        repo.write(&format!("{GROUP}/{target}"), &fs::read_to_string(repo.0.path().join(source)).unwrap());
    }
    repo.write(&format!("{GROUP}/terragrunt.values.hcl"), &format!("data = {{ name = \"{name}\" }}\n"));
    let root = repo.0.path().canonicalize().unwrap();
    repo.write(
        &format!("{GROUP}/.terragrunt-stack/store/terragrunt.values.hcl"),
        &format!("directory = \"{}\"\n", root.display()),
    );
    repo.write(GENERATED_APP, &format!("name = \"{name}\"\nlinks = {{ db = \"store\" }}\n"));
}

fn generated_pair() -> (Repo, Repo) {
    generate_both(runtime_stack())
}

fn generate_both(repo: Repo) -> (Repo, Repo) {
    let base = Repo(tempfile::Builder::new().prefix("base with spaces ").tempdir().unwrap());
    repo.git(&["clone", "-q", "--local", ".", base.0.path().to_str().unwrap()]);
    materialize(&repo, "before");
    materialize(&base, "before");
    (repo, base)
}

#[test]
fn generated_comparison_normalizes_roots_and_preserves_cascades() {
    let (repo, base) = generated_pair();
    let args = [COMPARE, GENERATED_BASE, base.0.path().to_str().unwrap()];
    assert!(!repo.run(&[COMPARE, GENERATED]).status.success());
    assert!(repo.check(&[COMPARE], ALL).contains("treating all units as changed"));
    repo.check(&args, &[]);
    repo.write("runtime.json", r#"{"name":"after"}"#);
    repo.commit();
    materialize(&repo, "after");
    repo.check(&args, &["app"]);
    repo.write("modules/store/main.tf", "# edited");
    repo.commit();
    repo.check(&[GENERATED, DIRECT], &["store"]);
    repo.check(&[GENERATED, "--strict"], &["app", "store"]);
    repo.check(&args, &["app", "store"]);
    repo.check(&[args[0], args[1], args[2], DIRECT], &["app", "store"]);
}

#[test]
fn generated_base_uncertainty_never_suppresses_changes() {
    let (repo, base) = generated_pair();
    let args = [COMPARE, GENERATED_BASE, base.0.path().to_str().unwrap()];
    fs::remove_file(base.0.path().join(GENERATED_APP)).unwrap();
    assert!(repo.check(&args, ALL).contains("merge-base stack evaluation failed"));
    materialize(&base, "before");
    base.write("runtime.json", r#"{"name":"dirty"}"#);
    assert!(repo.check(&args, ALL).contains("tracked files differ"));
    base.commit();
    assert!(repo.check(&args, ALL).contains("independent checkout"));
    assert!(repo.check(&[COMPARE, GENERATED_BASE, "."], ALL).contains("independent checkout"));
}

#[test]
fn generated_data_cannot_supply_expressions_or_escape_the_checkout() {
    let repo = runtime_stack();
    materialize(&repo, "before");
    for attr in [
        r#"name = run_cmd("private-marker")"#,
        r#"name = "${get_env(\"private-marker\")}""#,
        r#"name = "${1 + 2}""#,
        r#"name = { k = "private-marker", k = "again" }"#,
        r#"name = "unterminated private-marker"#,
        r#"name = { (get_env("private-marker")) = 1 }"#,
    ] {
        repo.write(GENERATED_APP, &format!("links = {{ db = \"store\" }}\n{attr}\n"));
        let output = repo.run(&[GENERATED]);
        assert!(!output.status.success(), "{attr}");
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private-marker"));
    }
    repo.write(GENERATED_APP, "links = { db = \"../../../../../../outside\" }\n");
    assert!(!repo.run(&[GENERATED]).status.success());
    fs::remove_file(repo.0.path().join(GENERATED_APP)).unwrap();
    assert!(!repo.run(&[GENERATED]).status.success());
    materialize(&repo, "before");
    repo.write(
        "live/terragrunt.stack.hcl",
        "unit \"bad\" {\n path = \"../../outside\"\n source = \"../modules/app\"\n}",
    );
    assert!(!repo.run(&[GENERATED]).status.success());
}

#[cfg(unix)]
#[test]
fn generated_values_reject_file_and_parent_symlinks() {
    use std::os::unix::fs::symlink;
    let repo = runtime_stack();
    materialize(&repo, "before");
    for path in [GENERATED_APP, GROUP] {
        let path = repo.0.path().join(path);
        let target = path.with_extension("moved");
        fs::rename(&path, &target).unwrap();
        symlink(&target, &path).unwrap();
        assert!(!repo.run(&[GENERATED]).status.success());
        fs::remove_file(&path).unwrap();
        fs::rename(&target, &path).unwrap();
    }
}

#[test]
fn generated_comparison_keeps_git_arguments_and_hcl_data_inert() {
    let (repo, base) = generated_pair();
    let dir = base.0.path().to_str().unwrap();
    repo.write(
        GENERATED_APP,
        r#"name = "$${run_cmd(\"unused\")} $(echo inert)"
links = { db = "store" }
"#,
    );
    repo.check(&[COMPARE, GENERATED_BASE, dir], &["app"]);
    for arg in ["--base-ref=--output=unexpected", "--base-ref=base; echo bad > unexpected"] {
        let out = Command::new(env!("CARGO_BIN_EXE_terragrunt-dag"))
            .current_dir(repo.0.path())
            .args(["live", "--format", "gha", COMPARE, GENERATED_BASE, dir, arg])
            .output()
            .unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("treating all units as changed"));
        assert!(!repo.0.path().join("unexpected").exists());
    }
}

#[test]
fn generated_inputs_cannot_redirect_a_dependency_through_a_symlink_or_missing_unit() {
    let repo = runtime_stack();
    materialize(&repo, "before");
    repo.write(GENERATED_APP, "links = { db = \"absent\" }\n");
    assert!(!repo.run(&[GENERATED]).status.success());
    #[cfg(unix)]
    {
        let units = repo.0.path().join(GROUP).join(".terragrunt-stack");
        std::os::unix::fs::symlink(units.join("store"), units.join("absent")).unwrap();
        assert!(!repo.run(&[GENERATED]).status.success());
    }
}

#[test]
fn runtime_locals_do_not_erase_static_edges_or_execute_commands() {
    let repo = runtime_stack();
    let stack = fs::read_to_string(repo.0.path().join("live/terragrunt.stack.hcl")).unwrap();
    repo.write(
        "live/terragrunt.stack.hcl",
        &stack.replace(r#"file("${get_repo_root()}/runtime.json")"#, r#"run_cmd("touch", "unexpected")"#),
    );
    repo.commit();
    repo.git(&["branch", "-f", "base"]);
    repo.write("modules/store/main.tf", "# edited");
    repo.commit();
    repo.check(&[], &["app", "store"]);
    assert!(!repo.run(&["--strict"]).status.success());
    materialize(&repo, "before");
    repo.check(&[GENERATED], &["app", "store"]);
    assert!(!repo.0.path().join("unexpected").exists());
    assert!(!repo.0.path().join("live/unexpected").exists());
}

#[test]
fn string_trim_arguments_do_not_watch_matching_directories() {
    let repo = Repo::new(ROOT);
    repo.write(
        "common.hcl",
        r#"locals {
  name = trimprefix(path_relative_to_include(), "live/")
  trimmed = trimsuffix("label", "live/")
  key = trim("key", "live/")
}"#,
    );
    repo.commit();
    repo.git(&["branch", "-f", "base"]);
    repo.write("live/unrelated.txt", "edited");
    repo.commit();
    repo.check(&[], &[]);
    repo.check(&[COMPARE], &[]);
}

#[test]
fn broad_watches_match_git_files_but_never_stack_input_changes() {
    let repo = runtime_stack();
    repo.write(
        "modules/other/terragrunt.hcl",
        r#"locals {
  configs = mark_glob_as_read("${get_repo_root()}/live/**/*")
}"#,
    );
    repo.commit();
    repo.git(&["branch", "-f", "base"]);
    let (repo, base) = generate_both(repo);
    let dir = base.0.path().to_str().unwrap();
    let args = [COMPARE, GENERATED_BASE, dir, DIRECT];
    repo.write("runtime.json", r#"{"name":"after"}"#);
    repo.commit();
    materialize(&repo, "after");
    repo.check(&args, &["app"]);
    repo.check(&[COMPARE, GENERATED_BASE, dir, "--filter", "**/other"], &[]);
    repo.write("live/config/shared.yaml", "changed");
    repo.commit();
    repo.check(&args, &["app", "other"]);
}

#[test]
fn disabled_dependencies_do_not_create_edges_cycles_or_cascades() {
    let repo = Repo::new(ROOT);
    for guard in [
        "false",
        "local.on",
        r#"local.on && local.target != """#,
        "values.region == \"east\"",
        r#"local.target == "other""#,
        r#"local.target != "store""#,
        r#"local.target == "other" ? true : false"#,
    ] {
        repo.write(
            "modules/app/terragrunt.hcl",
            &format!(
                r#"
locals {{
  on = false
  target = lookup({{ key = "store" }}, "key", "")
}}
dependency "store" {{
  enabled = {guard}
  config_path = "../${{local.target}}"
}}
dependency "unused" {{
  enabled = {guard}
  config_path = missing.path
}}
"#
            ),
        );
        repo.commit();
        repo.git(&["branch", "-f", "base"]);
        repo.write("modules/store/main.tf", &format!("# {guard}"));
        repo.commit();
        repo.check(&["--strict"], &["store"]);
    }
}

#[test]
fn unknown_dependency_guards_retain_edges() {
    let repo = Repo::new(ROOT);
    for guard in [
        "true",
        "local.unknown",
        r#"fileexists("flag")"#,
        "try(unknown(), false)",
        "local.runtime",
        r#"local.label == "example""#,
        r#"local.label != "other" ? true : false"#,
    ] {
        repo.write(
            "modules/app/terragrunt.hcl",
            &format!(
                r#"
locals {{
  label = "example"
  runtime = try(run_cmd("false"), false)
}}
dependency "store" {{
  enabled = {guard}
  config_path = "../store"
}}
"#
            ),
        );
        repo.commit();
        repo.git(&["branch", "-f", "base"]);
        repo.write("modules/store/main.tf", &format!("# {guard}"));
        repo.commit();
        repo.check(&["--strict"], &["app", "store"]);
    }
}

#[test]
fn parent_literals_and_enabled_conditions_use_the_consuming_unit_directory() {
    let repo = Repo::new(ROOT);
    repo.write(
        "live/settings.hcl",
        r#"locals {
  db = "store"
  role = "primary"
  dynamic = run_cmd("touch", "unexpected")
}"#,
    );
    repo.write(
        "modules/app/terragrunt.hcl",
        r#"locals {
  target = read_terragrunt_config(find_in_parent_folders("settings.hcl")).locals.db
  base = dirname(find_in_parent_folders("settings.hcl"))
}
dependency "db" {
  config_path = format("%s/.terragrunt-stack/group/.terragrunt-stack/%s", local.base, local.target)
}"#,
    );
    repo.write(
        "modules/store/terragrunt.hcl",
        r#"locals {
  settings = read_terragrunt_config(find_in_parent_folders("settings.hcl"))
  present = fileexists("optional")
}
dependency "app" {
  enabled = local.present && local.settings.locals.role != "primary"
  config_path = "../app"
}"#,
    );
    repo.commit();
    repo.git(&["branch", "-f", "base"]);
    repo.write("modules/store/main.tf", "# changed");
    repo.commit();
    repo.check(&[COMPARE, "--strict"], &["app", "store"]);
    assert!(!repo.0.path().join("unexpected").exists());
    repo.write("live/settings.hcl", r#"locals { db = run_cmd("touch", "unexpected") }"#);
    assert!(!repo.run(&["--strict"]).status.success());
    assert!(!repo.0.path().join("unexpected").exists());
}

#[test]
fn included_paths_use_unit_context_and_format_arguments_are_inert() {
    let repo = Repo::empty();
    repo.write(
        "live/service/terragrunt.hcl",
        r#"terraform {}
include "common" {
  path = find_in_parent_folders("common.hcl")
}"#,
    );
    repo.write("live/%s/service/terragrunt.hcl", "terraform {}");
    repo.write(
        "live/common.hcl",
        r#"locals {
  unit = basename(path_relative_to_include())
}
dependency "data" {
  config_path = format("%s/live/%s/%s", get_repo_root(), "%s", local.unit)
}"#,
    );
    repo.commit();
    repo.git(&["branch", "base"]);
    repo.write("live/%s/service/terragrunt.hcl", "terraform {}\n# changed");
    repo.commit();
    repo.check(&["--strict"], &["service", "service"]);
}

#[test]
fn filtered_graphs_distinguish_excluded_dependencies_from_missing_targets() {
    let repo = Repo::new(ROOT);
    let output = repo.run(&["--strict", "--filter", "**/app"]);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(output.stderr.is_empty());
    let repo = runtime_stack();
    materialize(&repo, "before");
    for flags in [&[GENERATED, "--filter", "**/app"][..], &[GENERATED, "--strict", "--filter", "**/app"]] {
        let output = repo.run(flags);
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let matrix: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(matrix["include"].as_array().unwrap().len(), 1);
        assert!(output.stderr.is_empty());
    }
    repo.write(GENERATED_APP, "links = { db = \"absent\" }\n");
    assert!(!repo.run(&[GENERATED, "--filter", "**/app"]).status.success());
}
