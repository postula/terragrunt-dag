//! Seal and consume reviewed Terragrunt plans using the discovered project order.

use super::DiscoveredProjects;
use super::inputs::{self, Render};
use super::report::{JournalEvent, Status};
use camino::{Utf8Path, Utf8PathBuf};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::{NamedTempFile, TempPath};
use terragrunt_dag::output::{analyze_dependency_linkage, report_generated_projects};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(clap::Args)]
pub(super) struct Inputs {
    /// Directory containing <unit>/plan.bin and manifest.json
    #[arg(long)]
    bundle: Utf8PathBuf,
    /// Reviewed source revision from trusted CI metadata
    #[arg(long)]
    revision: String,
    /// Tree identity independently computed from the checkout
    #[arg(long)]
    tree: String,
    /// Deployment identity, including the scan root and environment
    #[arg(long)]
    target: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u8,
    revision: String,
    tree: String,
    target: String,
    created: u64,
    expires: u64,
    units: Vec<Unit>,
}

impl Manifest {
    fn valid_at(&self, time: u64) -> bool {
        (self.created..self.expires).contains(&time)
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Unit {
    dir: String,
    dependencies: Vec<String>,
    sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    inputs_sha256: Option<String>,
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

pub(super) fn sha256(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

impl Inputs {
    fn validate(&self, graph: &DiscoveredProjects) -> Result<Utf8PathBuf> {
        if graph.projects.is_empty() || !analyze_dependency_linkage(&graph.projects).dangling.is_empty() {
            return Err("Saved plans require a nonempty selection containing all resolved dependencies".into());
        }
        if [&self.revision, &self.tree, &self.target].iter().any(|s| s.trim().is_empty()) {
            return Err("Revision, tree and target are required".into());
        }
        Ok(self.bundle.canonicalize_utf8()?)
    }

    pub(super) fn seal(&self, graph: DiscoveredProjects, ttl: u64) -> Result<()> {
        let bundle = self.validate(&graph)?;
        let path = bundle.join("manifest.json");
        let created = now()?;
        let mut units = read_units(&graph, &bundle, None)?;
        for unit in &mut units {
            if !unit.dependencies.is_empty() {
                unit.inputs_sha256 = Some(inputs::sealed_digest(&bundle.join(&unit.dir), &unit.sha256)?);
            }
        }
        let manifest = Manifest {
            version: manifest_version(&units),
            revision: self.revision.clone(),
            tree: self.tree.clone(),
            target: self.target.clone(),
            created,
            expires: created.checked_add(ttl).ok_or("TTL overflow")?,
            units,
        };
        let bytes = serde_json::to_vec_pretty(&manifest)?;
        File::create_new(path)?.write_all(&bytes)?;
        println!("{}", sha256(&bytes));
        Ok(())
    }

    pub(super) fn apply(&self, graph: DiscoveredProjects, digest: &str, claims: &Utf8Path) -> Result<()> {
        let (manifest, snapshots) = self.verify(&graph, digest)?;
        consume(&graph.root, &manifest, snapshots, claims, digest)
    }

    /// Prints the approved manifest without claiming or running it.
    pub(super) fn print_verified(&self, graph: DiscoveredProjects, digest: &str) -> Result<()> {
        let (manifest, _) = self.verify(&graph, digest)?;
        println!("{}", serde_json::to_string(&manifest)?);
        Ok(())
    }

    fn verify(&self, graph: &DiscoveredProjects, digest: &str) -> Result<(Manifest, Vec<TempPath>)> {
        let bundle = self.validate(graph)?;
        let path = bundle.join("manifest.json");
        if !path.is_file() || path.canonicalize_utf8()? != path {
            return Err("Missing or unsafe manifest".into());
        }
        let bytes = fs::read(path)?;
        if sha256(&bytes) != digest {
            return Err("Manifest digest differs from approval".into());
        }
        let manifest: Manifest = serde_json::from_slice(&bytes)?;
        if manifest.version != manifest_version(&manifest.units)
            || manifest.revision != self.revision
            || manifest.tree != self.tree
            || manifest.target != self.target
        {
            return Err("Manifest version, revision, tree or target mismatch".into());
        }
        let mut snapshots = Vec::new();
        let mut actual = read_units(graph, &bundle, Some(&mut snapshots))?;
        for (unit, reviewed) in actual.iter_mut().zip(&manifest.units) {
            if !unit.dependencies.is_empty() {
                // Input values are checked only after the prerequisites have completed.
                if !reviewed.inputs_sha256.as_deref().is_some_and(inputs::valid_digest) {
                    return Err("Missing input digest. Generate and review fresh plans".into());
                }
                unit.inputs_sha256.clone_from(&reviewed.inputs_sha256);
            }
        }
        if manifest.units != actual {
            return Err("Unit selection, dependencies or plan checksum changed".into());
        }
        if !manifest.valid_at(now()?) {
            return Err("Plan expired or not yet valid".into());
        }
        Ok((manifest, snapshots))
    }
}

fn manifest_version(units: &[Unit]) -> u8 {
    if units.iter().any(|unit| !unit.dependencies.is_empty()) {
        2
    } else {
        1
    }
}

pub(super) fn unit_name(dir: String) -> String {
    if dir.is_empty() {
        ".".into()
    } else {
        dir
    }
}

// Derive every path from the current DAG. Manifest data never selects a file or working directory.
fn read_units(
    graph: &DiscoveredProjects,
    bundle: &Utf8Path,
    mut snapshots: Option<&mut Vec<TempPath>>,
) -> Result<Vec<Unit>> {
    let mut seen = HashSet::new();
    let mut units = Vec::new();
    for project in report_generated_projects(&graph.projects, &graph.root) {
        if project.dependencies.iter().any(|dep| !seen.contains(dep)) || !seen.insert(project.dir.clone()) {
            return Err("Cyclic, duplicate or unordered projects in plan selection".into());
        }
        let dir = graph.root.join(&project.dir);
        if !dir.starts_with(&graph.root) || dir.canonicalize_utf8()? != dir || !dir.join("terragrunt.hcl").is_file() {
            return Err(format!("Expected a materialized unit under the scan root: {dir}").into());
        }
        let path = bundle.join(&project.dir).join("plan.bin");
        if !path.is_file() || path.canonicalize_utf8()? != path {
            return Err(format!("Missing or unsafe saved plan: {path}").into());
        }
        let bytes = fs::read(&path)?;
        if bytes.is_empty() {
            return Err(format!("Empty saved plan: {path}").into());
        }
        if let Some(files) = &mut snapshots {
            // Hand Terragrunt exactly the bytes hashed here, even if the bundle is replaced later.
            let mut file = NamedTempFile::new()?;
            file.write_all(&bytes)?;
            files.push(file.into_temp_path());
        }
        units.push(Unit {
            dir: unit_name(project.dir),
            dependencies: project.dependencies.into_iter().map(unit_name).collect(),
            sha256: sha256(&bytes),
            inputs_sha256: None,
        });
    }
    Ok(units)
}

fn consume(
    root: &Utf8Path,
    manifest: &Manifest,
    snapshots: Vec<TempPath>,
    claims: &Utf8Path,
    digest: &str,
) -> Result<()> {
    // The journal itself is the irrevocable claim, including when empty after a crash.
    let journal = File::create_new(claims.join(format!("{digest}.jsonl"))).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            io::Error::new(error.kind(), "Plan already claimed")
        } else {
            error
        }
    })?;
    #[cfg(unix)]
    File::open(claims)?.sync_all()?;

    let mut applied = HashSet::new();
    for (index, (unit, plan)) in manifest.units.iter().zip(snapshots).enumerate() {
        let record = |status| -> Result<()> {
            let mut journal = &journal;
            let event = serde_json::to_string(&JournalEvent {
                index,
                status,
                unit: unit.dir.clone(),
            })?;
            writeln!(journal, "{event}")?;
            journal.sync_all()?;
            println!("{event}");
            Ok(())
        };
        let status = if unit.dependencies.iter().any(|dep| !applied.contains(dep)) {
            Status::Blocked
        } else if !manifest.valid_at(now()?) {
            Status::Expired
        } else if let Some(expected) = &unit.inputs_sha256
            && Render::read(&root.join(&unit.dir)).and_then(|render| render.digest()).as_ref().ok() != Some(expected)
        {
            Status::ReplanRequired
        } else if !manifest.valid_at(now()?) {
            // Resolving dependency outputs can take the plan past its deadline.
            Status::Expired
        } else {
            // State persistence failures can dump raw state on either stream.
            let mut options = File::options();
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let log = options.create_new(true).write(true).open(claims.join(format!("{digest}.{index}.log")))?;
            record(Status::Running)?;
            let result = Command::new("terragrunt")
                .current_dir(root.join(&unit.dir))
                .args(["run", "--no-auto-retry", "--", "apply"])
                .arg(&plan)
                .stdin(Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log)
                .status();
            match result {
                Ok(status) if status.success() => {
                    applied.insert(&unit.dir);
                    Status::Applied
                }
                Ok(_) => Status::Failed,
                Err(_) => Status::LaunchFailed,
            }
        };
        record(status)?;
    }
    if applied.len() != manifest.units.len() {
        return Err("Plan consumed. Inspect the claim journal, private logs and state before a fresh plan".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_expires_at_the_exact_deadline() {
        let manifest = Manifest {
            version: 1,
            revision: "source".into(),
            tree: "tree".into(),
            target: "test".into(),
            created: 100,
            expires: 200,
            units: Vec::new(),
        };
        assert!(!manifest.valid_at(99));
        assert!(manifest.valid_at(100));
        assert!(manifest.valid_at(199));
        assert!(!manifest.valid_at(200));
    }
}
