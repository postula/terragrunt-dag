//! Render public plan summaries and apply outcomes without reading execution logs.

mod pages;

use super::planner::Cell;
use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use pages::Pages;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{self, BufRead};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(clap::Args)]
pub(super) struct Options {
    /// Number of units selected before execution
    #[arg(long, required_unless_present = "expected_from", conflicts_with = "expected_from")]
    expected: Option<usize>,
    /// Matrix JSON file from discovery. Requires a result for exactly its units and returns them
    #[arg(long)]
    expected_from: Option<Utf8PathBuf>,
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
    /// Results with `--expected-from`, null unless they cover exactly the selected units.
    #[serde(skip_serializing_if = "Option::is_none")]
    units: Option<Option<Vec<Unit>>>,
}

#[derive(Deserialize)]
struct Matrix {
    include: Vec<Cell>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    units: Vec<Unit>,
    instructions: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Unit {
    pub unit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    environment: Option<String>,
    pub status: Status,
    #[serde(default)]
    pub create: u32,
    #[serde(default)]
    pub update: u32,
    #[serde(default)]
    pub destroy: u32,
    #[serde(default)]
    pub import: u32,
    #[serde(default)]
    pub forget: u32,
    #[serde(default)]
    pub text: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    Failed,
    Changed,
    Unchanged,
    Skipped,
    Applied,
    Running,
    LaunchFailed,
    Expired,
    Blocked,
    ReplanRequired,
}

impl Unit {
    pub(super) fn new(unit: String, status: Status, text: String) -> Self {
        Self {
            unit,
            environment: None,
            status,
            create: 0,
            update: 0,
            destroy: 0,
            import: 0,
            forget: 0,
            text,
        }
    }

    fn counts(&self) -> [u32; 5] {
        [self.create, self.update, self.destroy, self.import, self.forget]
    }

    fn priority(&self) -> u8 {
        match self.status {
            Status::Failed | Status::LaunchFailed | Status::Running => 0,
            Status::Changed if self.destroy > 0 || self.forget > 0 => 1,
            Status::Changed | Status::Expired | Status::Blocked | Status::ReplanRequired => 2,
            Status::Applied | Status::Unchanged | Status::Skipped => 3,
        }
    }

    fn detail(&self) -> String {
        match self.status {
            Status::Failed => "failed",
            Status::LaunchFailed => "launch failed",
            Status::Running => "interrupted (outcome unknown)",
            Status::Expired => "expired",
            Status::Blocked => "blocked",
            Status::ReplanRequired => "blocked (inputs changed or unreadable, replan and review)",
            Status::Applied => "applied",
            Status::Unchanged => "unchanged",
            Status::Skipped => "skipped",
            Status::Changed if self.counts() == [0; 5] => "outputs or moves only",
            Status::Changed => {
                let mut detail = format!("+{} ~{} -{}", self.create, self.update, self.destroy);
                for (count, action) in [(self.import, "import"), (self.forget, "forget")] {
                    if count > 0 {
                        detail.push_str(&format!(" · {count} {action}"));
                    }
                }
                return detail;
            }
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
        if matches!(event.status, Status::Changed | Status::Unchanged | Status::Skipped) {
            return Err("Unexpected plan status in apply journal".into());
        }
        if event.index == units.len() {
            units.push(Unit::new(event.unit, event.status, String::new()));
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

/// Merge the documents of several jobs, such as `cat */rows.json`.
fn documents(reader: impl BufRead) -> Result<Input> {
    let mut merged = Input::default();
    for document in serde_json::Deserializer::from_reader(reader).into_iter::<Input>() {
        let document = document.map_err(|_| "Invalid sanitized plan report")?;
        merged.units.extend(document.units);
        if let Some(text) = document.instructions
            && merged.instructions.replace(text).is_some()
        {
            return Err("Only one document can carry operator instructions".into());
        }
    }
    Ok(merged)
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
    skipped: usize,
    changed: usize,
    create: u64,
    update: u64,
    destroy: u64,
    import: u64,
    forget: u64,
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
            Status::Skipped => self.skipped += 1,
            Status::Changed => {
                self.changed += 1;
                self.create += u64::from(unit.create);
                self.update += u64::from(unit.update);
                self.destroy += u64::from(unit.destroy);
                self.import += u64::from(unit.import);
                self.forget += u64::from(unit.forget);
            }
            Status::Applied => self.applied += 1,
            Status::Running => self.interrupted += 1,
            Status::Expired => self.expired += 1,
            Status::Blocked | Status::ReplanRequired => self.blocked += 1,
        }
    }

    fn summary(&self, count: usize, expected: usize, journal: bool) -> String {
        let mut summary = if journal {
            format!(
                "### Terragrunt apply\n\n**{count} units reported · {} applied · {} failed · {} interrupted · {} blocked · {} expired**",
                self.applied, self.failed, self.interrupted, self.blocked, self.expired
            )
        } else {
            let skipped = match self.skipped {
                0 => String::new(),
                n => format!(" · {n} skipped"),
            };
            format!(
                "### Terragrunt plan\n\n**{count} units reported · {} changed · {} unchanged{skipped} · {} failed**",
                self.changed, self.unchanged, self.failed
            )
        };
        if count != expected {
            summary.push_str(&format!("\n\n**Incomplete report. Expected {expected} units, received {count}.**"));
        } else if count == 0 {
            summary.push_str(if journal {
                "\n\nNo recorded outcomes."
            } else {
                "\n\nNo eligible units."
            });
        }
        summary
    }

    fn state_only(&self) -> bool {
        self.import > 0 || self.forget > 0
    }

    fn row(&self, name: &str, journal: bool, state: bool) -> String {
        if journal {
            format!(
                "| {name} | {} | {} | {} | {} | {} |",
                self.applied, self.failed, self.interrupted, self.blocked, self.expired
            )
        } else {
            let mut row =
                format!("| {name} | {} | {} | {} | {} |", self.changed, self.create, self.update, self.destroy);
            if state {
                row.push_str(&format!(" {} | {} |", self.import, self.forget));
            }
            row
        }
    }
}

impl Options {
    pub(super) fn run(&self, root: Option<&Utf8Path>) -> Result<()> {
        let stdin = io::stdin().lock();
        let input = if self.journal {
            journal(stdin)?
        } else {
            documents(stdin)?
        };
        let report = self.render(root, input)?;
        serde_json::to_writer(io::stdout().lock(), &report)?;
        println!();
        Ok(())
    }

    /// Expected unit count, with the exact units when discovery supplied them.
    fn selection(&self) -> Result<(usize, Option<BTreeSet<String>>)> {
        let Some(path) = &self.expected_from else {
            return Ok((self.expected.ok_or("Expected units are required")?, None));
        };
        let matrix: Matrix = std::fs::read(path)
            .map_err(|e| e.to_string())
            .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string()))
            .map_err(|e| format!("Cannot read the matrix in {path}: {e}"))?;
        let mut units = BTreeSet::new();
        for cell in matrix.include {
            for unit in cell.units()? {
                if !units.insert(unit) {
                    return Err("Duplicate unit in the expected matrix".into());
                }
            }
        }
        Ok((units.len(), Some(units)))
    }

    fn render(&self, root: Option<&Utf8Path>, mut input: Input) -> Result<Report> {
        let limit = self.max_bytes.checked_sub(self.reserve_bytes).ok_or("Reserved bytes exceed page size")?;
        let (expected, selected) = self.selection()?;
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
            if !self.journal
                && !matches!(unit.status, Status::Changed | Status::Unchanged | Status::Skipped | Status::Failed)
            {
                return Err("Expected plan statuses".into());
            }
            if unit.status != Status::Changed && unit.counts() != [0; 5] {
                return Err("Only changed plans can include resource counts".into());
            }
            total.include(unit);
            if self.journal || unit.status == Status::Changed {
                groups.entry(unit.environment(root)).or_default().include(unit);
            }
        }
        let count = input.units.len();
        let received: BTreeSet<String> = input.units.iter().map(|unit| unit.unit.clone()).collect();
        let exact = selected.as_ref().is_none_or(|selected| *selected == received);
        let ok =
            exact && count == expected && total.failed == 0 && (!self.journal || (count > 0 && total.applied == count));
        let mut summary = total.summary(count, expected, self.journal);
        if !exact && count == expected {
            summary.push_str("\n\n**Incomplete report. The results do not match the selected units.**");
        }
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
        let state = total.state_only();
        if !groups.is_empty() {
            let heading = if self.journal {
                "| Environment | Applied | Failed | Interrupted | Blocked | Expired |\n|---|---:|---:|---:|---:|---:|"
            } else if state {
                "| Environment | Changed units | Create | Update | Destroy | Import | Forget |\n|---|---:|---:|---:|---:|---:|---:|"
            } else {
                "| Environment | Changed units | Create | Update | Destroy |\n|---|---:|---:|---:|---:|"
            };
            let rows = groups
                .iter()
                .map(|(name, group)| group.row(&escape(name), self.journal, state))
                .chain((groups.len() > 1).then(|| total.row("**Total**", self.journal, state)));
            pages.table(heading, rows)?;
        }
        let summary = pages.parts[0].clone();
        if let Some(selected) = &selected {
            for (units, problem) in
                [(selected.difference(&received), "missing"), (received.difference(selected), "not selected")]
            {
                for unit in units {
                    pages.push(format!("- <code>{}</code> · {problem}", escape(unit)))?;
                }
            }
        }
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
            units: selected.map(|_| exact.then_some(input.units)),
        })
    }
}
