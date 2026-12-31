//! Plan the units of one matrix cell and summarize them without exposing resource values.

use super::inputs::{Render, STAMP};
use super::plans::{sha256, unit_name};
use super::report::{Status, Unit};
use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use serde::Deserialize;
use serde_json::json;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::process::{Command, Stdio};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// A matrix entry in either shape emitted by `--format gha`.
#[derive(Deserialize)]
pub(super) struct Cell {
    #[serde(default)]
    skip: bool,
    #[serde(rename = "working-directory")]
    working_directory: Option<String>,
    units: Option<Vec<CellUnit>>,
}

#[derive(Deserialize)]
struct CellUnit {
    #[serde(rename = "working-directory")]
    working_directory: String,
}

impl Cell {
    /// Unit directories relative to the scan root, empty for the `--gha-empty-entry` placeholder.
    pub(super) fn units(self) -> Result<Vec<String>> {
        let units = match (self.skip, self.units, self.working_directory) {
            (true, ..) => return Ok(Vec::new()),
            (_, Some(units), _) => units.into_iter().map(|unit| unit.working_directory).collect(),
            (_, None, Some(dir)) => vec![dir],
            (_, None, None) => return Err("Matrix entry has neither units nor working-directory".into()),
        };
        Ok(units.into_iter().map(unit_name).collect())
    }
}

#[derive(clap::Args)]
pub(super) struct Options {
    /// Matrix entry as JSON, `toJSON(matrix)` in a workflow
    #[arg(long)]
    cell: String,
    /// Private directory receiving <unit>/plan.bin and <unit>/plan.txt, which can contain secrets
    #[arg(long)]
    bundle: Utf8PathBuf,
    /// Keep for_each keys in reported addresses instead of [*]
    #[arg(long)]
    show_instance_keys: bool,
    /// Bind rendered inputs to plan.bin for promotion of units with dependencies
    #[arg(long)]
    capture_inputs: bool,
}

impl Options {
    pub(super) fn run(&self, root: Option<&Utf8Path>) -> Result<()> {
        let root = root.ok_or("Root directory is required")?.canonicalize_utf8()?;
        let cell: Cell = serde_json::from_str(&self.cell).map_err(|e| format!("Invalid --cell: {e}"))?;
        let units = cell.units()?;

        let mut private = fs::DirBuilder::new();
        private.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut private, 0o700);
        private.create(&self.bundle)?;
        let bundle = self.bundle.canonicalize_utf8()?;

        let mut seen = HashSet::new();
        for unit in &units {
            let safe = unit == "." || Utf8Path::new(unit).components().all(|c| matches!(c, Utf8Component::Normal(_)));
            if !safe || !seen.insert(Utf8Path::new(unit)) {
                return Err(format!("Unsafe or duplicate unit in --cell: {unit:?}").into());
            }
            // A leftover plan would be reported as this run's result.
            let dir = output_dir(&bundle, unit);
            if dir.join("plan.bin").exists() || dir.join(STAMP).exists() {
                return Err(format!("The bundle already holds a plan for {unit}").into());
            }
        }

        let mut rows = Vec::new();
        for unit in units {
            eprintln!("Planning {unit}");
            let dir = output_dir(&bundle, &unit);
            private.create(&dir)?;
            rows.push(self.plan(&root, &dir, &unit).unwrap_or_else(|error| {
                eprintln!("Error: {unit}: {error}");
                Unit::new(unit, Status::Failed, "Planning failed. See the run log.".into())
            }));
        }
        serde_json::to_writer(io::stdout().lock(), &json!({ "units": rows }))?;
        println!();
        match rows.iter().filter(|row| row.status == Status::Failed).count() {
            0 => Ok(()),
            failed => Err(format!("{failed} of {} units failed to plan", rows.len()).into()),
        }
    }

    fn plan(&self, root: &Utf8Path, out: &Utf8Path, unit: &str) -> Result<Unit> {
        let dir = output_dir(root, unit);
        if !dir.join("terragrunt.hcl").is_file() || dir.canonicalize_utf8()? != dir {
            return Err("no terragrunt.hcl under the scan root, generate the stacks first".into());
        }
        let bin = out.join("plan.bin");
        let render = self.capture_inputs.then(|| Render::read(&dir)).transpose()?;
        // A plain `run` ignores `exclude` blocks. Filtering on the unit itself honors them and
        // leaves nested units out. The boundary keeps Terragrunt from scanning the whole
        // repository, as a variable because older versions reject the flag.
        let status = terragrunt(&dir)
            .env("TG_DISCOVERY_BOUNDARY", ".")
            .args(["--filter", "./", "--", "plan", "-no-color", "-input=false"])
            .arg(format!("-out={bin}"))
            .stdout(io::stderr())
            .status()?;
        if !status.success() {
            return Err(format!("terragrunt plan: {status}").into());
        }
        if !bin.is_file() {
            return Ok(Unit::new(unit.into(), Status::Skipped, String::new()));
        }

        let capture = match render {
            Some(inputs) => Some((inputs, sha256(&fs::read(&bin)?))),
            None => None,
        };
        let output = show(&dir, &["-json"], &bin)?;
        // `run_cmd` and hooks print to the same stream as OpenTofu.
        let start = output
            .match_indices("{\"format_version\"")
            .map(|(at, _)| at)
            .find(|&at| at == 0 || output.as_bytes()[at - 1] == b'\n')
            .ok_or("terragrunt show returned no JSON plan")?;
        let line = output[start..].lines().next().unwrap_or_default();
        let plan: Plan = serde_json::from_str(line).map_err(|e| format!("unreadable JSON plan: {e}"))?;
        let row = plan.summarize(unit, self.show_instance_keys)?;

        let text = show(&dir, &["-no-color"], &bin)?;
        fs::write(out.join("plan.txt"), text.strip_prefix(&output[..start]).unwrap_or(&text))?;
        if let Some((inputs, digest)) = capture {
            inputs.capture(&dir, out, line, digest)?;
        }
        Ok(row)
    }
}

fn output_dir(base: &Utf8Path, unit: &str) -> Utf8PathBuf {
    if unit == "." {
        base.to_owned()
    } else {
        base.join(unit)
    }
}

fn terragrunt(dir: &Utf8Path) -> Command {
    let mut command = Command::new("terragrunt");
    command.current_dir(dir).args(["run", "--non-interactive", "--no-color"]).stdin(Stdio::null());
    command
}

fn show(dir: &Utf8Path, args: &[&str], bin: &Utf8Path) -> Result<String> {
    let output = terragrunt(dir)
        .args(["--tf-forward-stdout", "--", "show"])
        .args(args)
        .arg(bin)
        .stderr(Stdio::inherit())
        .output()?;
    if !output.status.success() {
        return Err(format!("terragrunt show: {}", output.status).into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// The parts of `tofu show -json` that say what changes, never the values.
#[derive(Deserialize)]
struct Plan {
    format_version: String,
    #[serde(default)]
    errored: bool,
    #[serde(default)]
    resource_changes: Vec<Resource>,
    #[serde(default)]
    output_changes: std::collections::BTreeMap<String, Change>,
}

#[derive(Deserialize)]
struct Resource {
    address: String,
    previous_address: Option<String>,
    change: Change,
}

#[derive(Deserialize)]
struct Change {
    actions: Vec<String>,
    importing: Option<serde::de::IgnoredAny>,
}

impl Change {
    fn symbol(&self) -> Result<Option<&'static str>> {
        let actions: Vec<_> = self.actions.iter().map(String::as_str).collect();
        Ok(Some(match actions[..] {
            ["no-op"] | ["read"] => return Ok(None),
            ["create"] => "+",
            ["update"] => "~",
            ["delete"] => "-",
            ["delete", "create"] => "-/+",
            ["create", "delete"] => "+/-",
            ["forget"] => "forget",
            // OpenTofu keeps the old object when `lifecycle.destroy` is false.
            ["forget", "create"] | ["create", "forget"] => "forget/+",
            _ => return Err(format!("unsupported plan actions {actions:?}").into()),
        }))
    }
}

impl Plan {
    fn summarize(&self, unit: &str, keys: bool) -> Result<Unit> {
        if !self.format_version.starts_with("1.") || self.errored {
            return Err("incomplete plan or unsupported JSON plan format".into());
        }
        let address = |raw: &str| {
            if keys {
                raw.to_owned()
            } else {
                redact(raw)
            }
        };
        let mut row = Unit::new(unit.into(), Status::Unchanged, String::new());
        let mut lines = Vec::new();
        for resource in &self.resource_changes {
            let change = &resource.change;
            let symbol = change.symbol()?;
            let has = |action: &str| u32::from(change.actions.iter().any(|a| a == action));
            row.create += has("create");
            row.update += has("update");
            row.destroy += has("delete");
            row.forget += has("forget");
            row.import += u32::from(change.importing.is_some());

            let mut notes = String::new();
            if change.importing.is_some() {
                notes.push_str(" (import)");
            }
            if let Some(previous) = &resource.previous_address {
                notes.push_str(&format!(" (moved from {})", address(previous)));
            }
            if symbol.is_some() || !notes.is_empty() {
                lines.push(format!("{} {}{notes}", symbol.unwrap_or("="), address(&resource.address)));
            }
        }
        for (name, change) in &self.output_changes {
            if let Some(symbol) = change.symbol()? {
                lines.push(format!("{symbol} output.{name}"));
            }
        }
        if !lines.is_empty() {
            row.status = Status::Changed;
            row.text = lines.join("\n");
        }
        Ok(row)
    }
}

/// Replace quoted instance keys, which can hold names or emails, with `[*]`.
fn redact(address: &str) -> String {
    let mut result = String::new();
    let mut rest = address;
    while let Some(start) = rest.find("[\"") {
        result.push_str(&rest[..start]);
        result.push_str("[*]");
        let mut escaped = false;
        let end = rest[start + 2..].find(|c| {
            let closes = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            closes
        });
        // Drop the remainder of an address that never closes its key.
        rest = end.and_then(|end| rest[start + 2 + end + 1..].strip_prefix(']')).unwrap_or("");
    }
    result + rest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_keys_never_survive_redaction() {
        for (raw, expected) in [
            ("aws_instance.a", "aws_instance.a"),
            ("aws_instance.a[0]", "aws_instance.a[0]"),
            (r#"x.a["bob smith"]"#, "x.a[*]"),
            (r#"module.m["a.b"].x.a["c"]"#, "module.m[*].x.a[*]"),
            (r#"x.a["q\"] tail"]"#, "x.a[*]"),
            (r#"x.a["back\\"].b"#, "x.a[*].b"),
            (r#"x.a["open"#, "x.a[*]"),
        ] {
            assert_eq!(redact(raw), expected);
        }
    }

    fn summarize(plan: serde_json::Value) -> Result<Unit> {
        serde_json::from_value::<Plan>(plan).unwrap().summarize("u", false)
    }

    #[test]
    fn state_only_changes_are_not_mistaken_for_a_clean_plan() {
        let resource = |extra: serde_json::Value| {
            let mut resource = json!({"address": "x.a", "change": {"actions": ["no-op"]}});
            for (key, value) in extra.as_object().unwrap() {
                resource[key] = value.clone();
            }
            json!({"format_version": "1.2", "resource_changes": [resource]})
        };
        let clean = summarize(resource(json!({}))).unwrap();
        assert!(clean.status == Status::Unchanged && clean.text.is_empty());

        let import =
            summarize(resource(json!({"change": {"actions": ["no-op"], "importing": {"id": "secret"}}}))).unwrap();
        assert!(import.status == Status::Changed && import.import == 1);
        assert_eq!(import.text, "= x.a (import)");

        let moved = summarize(resource(json!({"previous_address": "x.old[\"k\"]"}))).unwrap();
        assert!(moved.status == Status::Changed);
        assert_eq!(moved.text, "= x.a (moved from x.old[*])");

        let forget = summarize(resource(json!({"change": {"actions": ["forget"]}}))).unwrap();
        assert!(forget.status == Status::Changed && forget.forget == 1 && forget.destroy == 0);
    }

    #[test]
    fn plans_that_cannot_be_trusted_are_errors() {
        assert!(summarize(json!({"format_version": "2.0"})).is_err());
        assert!(summarize(json!({"format_version": "1.2", "errored": true})).is_err());
        let future = json!([{"address": "x.a", "change": {"actions": ["teleport"]}}]);
        assert!(summarize(json!({"format_version": "1.2", "resource_changes": future})).is_err());
    }
}
