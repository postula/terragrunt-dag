//! Render public plan summaries and apply outcomes without reading execution logs.

mod pages;

use camino::{Utf8Component, Utf8Path};
use pages::Pages;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::io::{self, BufRead};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(clap::Args)]
pub(super) struct Options {
    /// Number of units selected before execution
    #[arg(long)]
    expected: usize,
    /// Read apply-plans JSON lines instead of a sanitized plan report
    #[arg(long)]
    journal: bool,
    /// Maximum published UTF-8 bytes per page, including caller additions
    #[arg(long, default_value_t = 60_000)]
    max_bytes: usize,
    /// Bytes reserved on every page for caller headers, links and navigation
    #[arg(long, default_value_t = 1024)]
    reserve_bytes: usize,
}

#[derive(Serialize)]
struct Report {
    ok: bool,
    summary: String,
    pages: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    units: Vec<Unit>,
    instructions: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Unit {
    unit: String,
    environment: Option<String>,
    status: Status,
    #[serde(default)]
    create: u32,
    #[serde(default)]
    update: u32,
    #[serde(default)]
    destroy: u32,
    #[serde(default)]
    text: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    Failed,
    Changed,
    Unchanged,
    Applied,
    Running,
    LaunchFailed,
    Expired,
    Blocked,
}

impl Unit {
    fn priority(&self) -> u8 {
        match self.status {
            Status::Failed | Status::LaunchFailed | Status::Running => 0,
            Status::Changed if self.destroy > 0 => 1,
            Status::Changed | Status::Expired | Status::Blocked => 2,
            Status::Applied | Status::Unchanged => 3,
        }
    }

    fn detail(&self) -> String {
        match self.status {
            Status::Failed => "failed",
            Status::LaunchFailed => "launch failed",
            Status::Running => "interrupted (outcome unknown)",
            Status::Expired => "expired",
            Status::Blocked => "blocked",
            Status::Applied => "applied",
            Status::Unchanged => "unchanged",
            Status::Changed if self.create == 0 && self.update == 0 && self.destroy == 0 => "outputs only",
            Status::Changed => return format!("+{} ~{} -{}", self.create, self.update, self.destroy),
        }
        .into()
    }

    fn environment(&self, root: Option<&Utf8Path>) -> String {
        if let Some(name) = &self.environment {
            return name.clone();
        }
        if let Some(root) = root {
            for ancestor in Utf8Path::new(&self.unit).ancestors() {
                if root.join(ancestor).join("env.hcl").is_file() {
                    return if ancestor.as_str().is_empty() {
                        ".".into()
                    } else {
                        ancestor.to_string()
                    };
                }
            }
        }
        "Other".into()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JournalEvent {
    pub index: usize,
    pub status: Status,
    pub unit: String,
}

fn journal(reader: impl BufRead) -> Result<Input> {
    let mut units: Vec<Unit> = Vec::new();
    for line in reader.lines() {
        let event: JournalEvent = serde_json::from_str(&line?).map_err(|_| "Invalid apply journal record")?;
        if matches!(event.status, Status::Changed | Status::Unchanged) {
            return Err("Unexpected plan status in apply journal".into());
        }
        if event.index == units.len() {
            units.push(Unit {
                unit: event.unit,
                status: event.status,
                environment: None,
                create: 0,
                update: 0,
                destroy: 0,
                text: String::new(),
            });
        } else if let Some(unit) = units.get_mut(event.index)
            && unit.status == Status::Running
            && event.status != Status::Running
            && unit.unit == event.unit
        {
            unit.status = event.status;
        } else {
            return Err("Missing or conflicting journal records".into());
        }
    }
    Ok(Input {
        units,
        instructions: None,
    })
}

// Labels occur outside code fences, including in Markdown table cells.
fn escape(label: &str) -> String {
    use std::fmt::Write;
    let mut result = String::new();
    for ch in label.chars() {
        if ch.is_ascii_punctuation() && !"/._-".contains(ch) {
            write!(result, "&#{};", ch as u32).unwrap();
        } else {
            result.push(ch);
        }
    }
    result
}

#[derive(Default)]
struct Totals {
    failed: usize,
    unchanged: usize,
    changed: usize,
    create: u64,
    update: u64,
    destroy: u64,
    applied: usize,
    interrupted: usize,
    expired: usize,
    blocked: usize,
}

impl Totals {
    fn include(&mut self, unit: &Unit) {
        match unit.status {
            Status::Failed | Status::LaunchFailed => self.failed += 1,
            Status::Unchanged => self.unchanged += 1,
            Status::Changed => {
                self.changed += 1;
                self.create += u64::from(unit.create);
                self.update += u64::from(unit.update);
                self.destroy += u64::from(unit.destroy);
            }
            Status::Applied => self.applied += 1,
            Status::Running => self.interrupted += 1,
            Status::Expired => self.expired += 1,
            Status::Blocked => self.blocked += 1,
        }
    }

    fn summary(&self, count: usize, options: &Options) -> String {
        let mut summary = if options.journal {
            format!(
                "### Terragrunt apply\n\n**{count} units reported · {} applied · {} failed · {} interrupted · {} blocked · {} expired**",
                self.applied, self.failed, self.interrupted, self.blocked, self.expired
            )
        } else {
            format!(
                "### Terragrunt plan\n\n**{count} units reported · {} changed · {} unchanged · {} failed**",
                self.changed, self.unchanged, self.failed
            )
        };
        if count != options.expected {
            summary.push_str(&format!(
                "\n\n**Incomplete report. Expected {} units, received {count}.**",
                options.expected
            ));
        } else if count == 0 {
            summary.push_str(if options.journal {
                "\n\nNo recorded outcomes."
            } else {
                "\n\nNo eligible units."
            });
        }
        summary
    }

    fn row(&self, name: &str, journal: bool) -> String {
        if journal {
            format!(
                "| {name} | {} | {} | {} | {} | {} |",
                self.applied, self.failed, self.interrupted, self.blocked, self.expired
            )
        } else {
            format!("| {name} | {} | {} | {} | {} |", self.changed, self.create, self.update, self.destroy)
        }
    }
}

impl Options {
    pub(super) fn run(&self, root: Option<&Utf8Path>) -> Result<()> {
        let stdin = io::stdin().lock();
        let input: Input = if self.journal {
            journal(stdin)?
        } else {
            serde_json::from_reader(stdin).map_err(|_| "Invalid sanitized plan report")?
        };
        let report = self.render(root, input)?;
        serde_json::to_writer(io::stdout().lock(), &report)?;
        println!();
        Ok(())
    }

    fn render(&self, root: Option<&Utf8Path>, mut input: Input) -> Result<Report> {
        let limit = self.max_bytes.checked_sub(self.reserve_bytes).ok_or("Reserved bytes exceed page size")?;
        let mut pages = Pages {
            limit,
            parts: Vec::new(),
        };
        let mut seen = HashSet::new();
        let mut groups = BTreeMap::<String, Totals>::new();
        let mut total = Totals::default();
        for unit in &input.units {
            let path = Utf8Path::new(&unit.unit);
            if unit.unit.trim().is_empty()
                || unit.unit.chars().any(char::is_control)
                || (unit.unit != "." && path.components().any(|c| !matches!(c, Utf8Component::Normal(_))))
                || !seen.insert(path)
                || unit.environment.as_ref().is_some_and(|s| s.trim().is_empty() || s.chars().any(char::is_control))
            {
                return Err("Invalid or duplicate report unit or environment".into());
            }
            if !self.journal && !matches!(unit.status, Status::Changed | Status::Unchanged | Status::Failed) {
                return Err("Expected plan statuses".into());
            }
            if unit.status != Status::Changed && (unit.create, unit.update, unit.destroy) != (0, 0, 0) {
                return Err("Only changed plans can include resource counts".into());
            }
            total.include(unit);
            if self.journal || unit.status == Status::Changed {
                groups.entry(unit.environment(root)).or_default().include(unit);
            }
        }
        let count = input.units.len();
        let ok =
            count == self.expected && total.failed == 0 && (!self.journal || (count > 0 && total.applied == count));
        let mut summary = total.summary(count, self);
        if ok
            && total.changed > 0
            && let Some(text) = input.instructions.filter(|s| !s.is_empty())
        {
            let (block, rest) = pages::fenced(&text, limit)?;
            if !rest.is_empty() {
                return Err("Operator instructions must fit in the summary".into());
            }
            summary.push_str(&format!("\n\n**Operator instructions**\n\n{block}"));
        }
        pages.push(summary)?;
        if !groups.is_empty() {
            let heading = if self.journal {
                "| Environment | Applied | Failed | Interrupted | Blocked | Expired |\n|---|---:|---:|---:|---:|---:|"
            } else {
                "| Environment | Changed units | Create | Update | Destroy |\n|---|---:|---:|---:|---:|"
            };
            let rows = groups
                .iter()
                .map(|(name, group)| group.row(&escape(name), self.journal))
                .chain((groups.len() > 1).then(|| total.row("**Total**", self.journal)));
            pages.table(heading, rows)?;
        }
        let summary = pages.parts[0].clone();
        input.units.sort_by(|a, b| a.priority().cmp(&b.priority()).then_with(|| a.unit.cmp(&b.unit)));
        let mut clean = Vec::new();
        for unit in &input.units {
            if unit.status == Status::Unchanged {
                clean.push(unit.unit.as_str());
                continue;
            }
            let label = format!("<code>{}</code> · {}", escape(&unit.unit), unit.detail());
            if unit.text.is_empty() {
                pages.push(format!("- {label}"))?;
            } else {
                pages.details(&label, &unit.text)?;
            }
        }
        if !clean.is_empty() {
            pages.details(&format!("Unchanged units ({})", clean.len()), &clean.join("\n"))?;
        }
        Ok(Report {
            ok,
            summary,
            pages: pages.parts,
        })
    }
}
