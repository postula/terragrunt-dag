//! Bind rendered Terragrunt inputs to a saved plan without publishing their values.

use super::plans::sha256;
use camino::Utf8Path;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::process::{Command, Stdio};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize)]
pub(super) struct Render {
    inputs: BTreeMap<String, Value>,
}

impl Render {
    pub(super) fn read(dir: &Utf8Path) -> Result<Self> {
        // Both streams can contain credentials. Never forward diagnostics or raw JSON.
        let output = Command::new("terragrunt")
            .current_dir(dir)
            .args(["render", "--json", "--non-interactive", "--no-color"])
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err("Cannot render Terragrunt inputs".into());
        }
        serde_json::from_slice(&output.stdout).map_err(|_| "Unreadable Terragrunt inputs".into())
    }

    pub(super) fn digest(&self) -> Result<String> {
        Ok(sha256(&serde_json::to_vec(&self.inputs)?))
    }

    pub(super) fn capture(&self, dir: &Utf8Path, out: &Utf8Path, plan: &str, plan_sha256: String) -> Result<()> {
        #[derive(Deserialize)]
        struct Variables {
            #[serde(default)]
            variables: BTreeMap<String, Value>,
        }
        let saved: Variables = serde_json::from_str(plan).map_err(|_| "Unreadable saved variables")?;
        if self.inputs != Self::read(dir)?.inputs
            || self
                .inputs
                .iter()
                .any(|(key, value)| saved.variables.get(key).and_then(|v| v.get("value")) != Some(value))
        {
            return Err("Terragrunt inputs changed or differ from saved plan variables".into());
        }
        if sha256(&fs::read(out.join("plan.bin"))?) != plan_sha256 {
            return Err("Saved plan changed during input capture".into());
        }
        let stamp = Stamp {
            plan_sha256,
            inputs_sha256: self.digest()?,
        };
        serde_json::to_writer(File::create_new(out.join(STAMP))?, &stamp)?;
        Ok(())
    }
}

pub(super) const STAMP: &str = "inputs.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stamp {
    plan_sha256: String,
    inputs_sha256: String,
}

/// Only sealing needs the temporary stamp. The reviewed manifest carries the digest thereafter.
pub(super) fn sealed_digest(dir: &Utf8Path, plan_sha256: &str) -> Result<String> {
    let path = dir.join(STAMP);
    if !path.is_file() || path.canonicalize_utf8()? != path {
        return Err(format!("Missing or unsafe {path}. Replan dependent units with --capture-inputs").into());
    }
    let stamp: Stamp = serde_json::from_slice(&fs::read(path)?).map_err(|_| "Unreadable input stamp")?;
    if stamp.plan_sha256 != plan_sha256 || !valid_digest(&stamp.inputs_sha256) {
        return Err("Invalid input stamp or saved plan changed since input capture".into());
    }
    Ok(stamp.inputs_sha256)
}

pub(super) fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
