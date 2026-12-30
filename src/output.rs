//! JSON/YAML output serialization.

use crate::Project;
use crate::changes::compute_changed_units_with_inputs;
use camino::Utf8PathBuf;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use thiserror::Error;

/// One emitted project, as shown in the `--verbose` report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedProject {
    /// Directory relative to the scan root.
    pub dir: String,
    pub layer: u32,
    /// Root-relative dependencies, restricted to targets that were emitted.
    pub dependencies: Vec<String>,
}

/// Summarize the projects being emitted, ordered by layer then path.
///
/// Dependencies are filtered to the emitted set so the listing shows what
/// layering actually ordered on rather than every declared edge. Callers that
/// need the dropped edges use [`analyze_dependency_linkage`].
pub fn report_generated_projects(projects: &[Project], root: &camino::Utf8Path) -> Vec<ReportedProject> {
    let layers = compute_layers(projects, None);
    let emitted: HashSet<&str> = projects.iter().map(|p| p.dir.as_str()).collect();

    let rel =
        |p: &str| camino::Utf8Path::new(p).strip_prefix(root).map(|r| r.to_string()).unwrap_or_else(|_| p.to_string());

    let mut reported: Vec<ReportedProject> = projects
        .iter()
        .map(|p| {
            let mut dependencies: Vec<String> =
                p.project_dependencies.iter().filter(|d| emitted.contains(d.as_str())).map(|d| rel(d)).collect();
            dependencies.sort();

            ReportedProject {
                dir: rel(p.dir.as_str()),
                layer: layers.get(&p.name).copied().unwrap_or(0),
                dependencies,
            }
        })
        .collect();

    reported.sort_by(|a, b| a.layer.cmp(&b.layer).then_with(|| a.dir.cmp(&b.dir)));
    reported
}

/// A declared dependency that no emitted project occupies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DanglingDependency {
    pub project: String,
    /// Directory of the unit declaring the dependency.
    pub project_dir: String,
    pub target: String,
}

/// Summary of how many dependency edges survive into the layering pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyLinkage {
    /// Dependencies naming a directory outside the emitted set.
    pub dangling: Vec<DanglingDependency>,
    /// Dependencies resolving to an emitted project.
    pub resolved: usize,
}

impl DependencyLinkage {
    /// Every declared dependency dangles, so layering has nothing to order by
    /// and emits a flat layer 0. Legitimate when a filter removed the targets,
    /// otherwise the paths are anchored to the wrong tree.
    pub fn is_fully_collapsed(&self) -> bool {
        self.resolved == 0 && !self.dangling.is_empty()
    }
}

/// Classify dependency edges as resolved or dangling.
///
/// [`compute_layers`] silently drops dependencies it cannot map to a project,
/// which turns a mis-anchored dependency path into a unit that looks
/// independent. This reports what was dropped.
pub fn analyze_dependency_linkage(projects: &[Project]) -> DependencyLinkage {
    let dirs: HashSet<&str> = projects.iter().map(|p| p.dir.as_str()).collect();

    let mut dangling = Vec::new();
    let mut resolved = 0;

    for project in projects {
        for dep in &project.project_dependencies {
            if dirs.contains(dep.as_str()) {
                resolved += 1;
            } else {
                dangling.push(DanglingDependency {
                    project: project.name.clone(),
                    project_dir: project.dir.to_string(),
                    target: dep.clone(),
                });
            }
        }
    }

    DependencyLinkage {
        dangling,
        resolved,
    }
}

/// Compute execution order layers from project dependencies.
/// Returns a map from project name to layer number.
///
/// Layer 0 = no dependencies (can run first, in parallel)
/// Layer N = depends only on projects in layers 0..N-1
///
/// Dependencies in projects are absolute paths, so we need to convert them
/// to names using base_dir before comparison.
fn compute_layers(projects: &[Project], _base_dir: Option<&Utf8PathBuf>) -> HashMap<String, u32> {
    let refs: Vec<&Project> = projects.iter().collect();
    compute_layers_of(&refs)
}

/// Layer assignment over an arbitrary subset of projects.
///
/// Layers are always relative to the set passed in: dependencies on projects
/// outside the set are ignored, exactly as [`compute_layers`] ignores paths it
/// cannot map to a project. Callers that filter units out must use this so the
/// surviving units are renumbered densely from 0 rather than keeping indices
/// from the unfiltered DAG.
fn compute_layers_of(projects: &[&Project]) -> HashMap<String, u32> {
    let mut layers: HashMap<String, u32> = HashMap::new();

    // Build a mapping from absolute path to project name
    // This allows us to look up dependency paths and find their project names
    let mut path_to_name: HashMap<String, String> = HashMap::new();
    for p in projects {
        path_to_name.insert(p.dir.to_string(), p.name.clone());
    }

    // Iteratively assign layers
    let mut changed = true;
    while changed {
        changed = false;

        for project in projects {
            if layers.contains_key(&project.name) {
                continue;
            }

            // Convert dependency paths to names for comparison
            let dep_names: Vec<String> = project
                .project_dependencies
                .iter()
                .filter_map(|dep_path| path_to_name.get(dep_path).cloned())
                .collect();

            // Check if all dependencies have been assigned layers
            let deps_layers: Option<Vec<u32>> =
                dep_names.iter().map(|dep_name| layers.get(dep_name).copied()).collect();

            match deps_layers {
                Some(dep_layers) if dep_names.is_empty() || dep_layers.len() == dep_names.len() => {
                    // All deps resolved (or no deps) - assign layer
                    let max_dep_layer = dep_layers.into_iter().max().unwrap_or(0);
                    let my_layer = if dep_names.is_empty() {
                        0
                    } else {
                        max_dep_layer + 1
                    };
                    layers.insert(project.name.clone(), my_layer);
                    changed = true;
                }
                _ => {
                    // Dependencies not yet resolved, try again next iteration
                }
            }
        }
    }

    // Assign layer 0 to any remaining projects (circular deps or unknown deps)
    for project in projects {
        layers.entry(project.name.clone()).or_insert(0);
    }

    layers
}

/// The units one matrix cell runs, paired with the layer the cell lands in.
type LayerCell<'a> = (u32, Vec<&'a Project>);

/// Group units into matrix cells and give each cell its final layer.
///
/// Both knobs exist because a layer wider than the matrix cap can be narrowed
/// two ways, and they cost different things:
///
/// * `units_per_job` packs consecutive units of a layer into one cell. Cell
///   count drops without depth changing: units sharing a layer are mutually
///   independent, so one job can run them back to back.
/// * `max_cells_per_layer` caps how many cells a layer may hold, splitting a
///   wider layer into consecutive layers and shifting everything above it up.
///   This adds a barrier per split, so it is applied second, to whatever
///   `units_per_job` could not absorb. `0` disables splitting.
///
/// Splitting is always safe: [`compute_layers_of`] assigns a unit
/// `max(dep layers) + 1`, so any partition of a layer into consecutive layers
/// preserves every edge. It costs parallelism, never correctness.
///
/// Units are ordered by name before chunking, so the same input always yields
/// the same cell assignment; consumers keying caches or PR comments on a unit's
/// position would otherwise see it move between reruns.
fn assign_cells<'a>(
    retained: &[&'a Project],
    layers: &HashMap<String, u32>,
    units_per_job: u32,
    max_cells_per_layer: u32,
) -> Vec<LayerCell<'a>> {
    let units_per_job = (units_per_job as usize).max(1);

    let mut by_layer: BTreeMap<u32, Vec<&'a Project>> = BTreeMap::new();
    for p in retained {
        by_layer.entry(layers.get(&p.name).copied().unwrap_or(0)).or_default().push(p);
    }

    let mut assigned: Vec<LayerCell<'a>> = Vec::new();
    let mut shift = 0u32;
    for (layer, mut units) in by_layer {
        units.sort_by(|a, b| a.name.cmp(&b.name));

        let cells: Vec<&[&'a Project]> = units.chunks(units_per_job).collect();
        let per_layer = match max_cells_per_layer {
            0 => cells.len().max(1),
            n => n as usize,
        };

        for (offset, group) in cells.chunks(per_layer).enumerate() {
            for cell in group {
                assigned.push((layer + shift + offset as u32, cell.to_vec()));
            }
        }
        shift += cells.len().div_ceil(per_layer) as u32 - 1;
    }
    assigned
}

/// Number of layer buckets a layer assignment needs: max index + 1, or 0 if empty.
fn layer_depth(layers: &HashMap<String, u32>) -> u32 {
    layers.values().max().map(|m| m + 1).unwrap_or(0)
}

/// Output format containing all discovered projects
#[derive(Debug, Serialize, Deserialize)]
pub struct Output {
    pub projects: Vec<Project>,
}

impl Output {
    pub fn new(projects: Vec<Project>) -> Self {
        Self {
            projects,
        }
    }

    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(self)
    }

    pub fn to_yaml(&self) -> Result<String, yaml_serde::Error> {
        yaml_serde::to_string(self)
    }
}

/// Output format options
#[derive(Debug, Clone, Copy, PartialEq, clap::ValueEnum)]
pub enum OutputFormat {
    Json,
    Yaml,
    Atlantis,
    Digger,
    Gha,
}

/// Configuration options for output generation
#[derive(Debug, Clone)]
pub struct OutputConfig {
    /// Base directory to make paths relative to
    pub base_dir: Option<Utf8PathBuf>,
    /// Terraform version (for Atlantis)
    pub terraform_version: Option<String>,
    /// Default workflow name
    pub workflow: Option<String>,
    /// Default workspace
    pub workspace: Option<String>,
    /// Whether to include the project's own directory in watch patterns
    pub include_self_in_watch: bool,
    /// Enable autoplan in Atlantis output (default: true)
    pub autoplan_enabled: bool,
    /// Enable automerge in Atlantis output (default: false)
    pub automerge: bool,
    /// Enable parallel_apply in Atlantis output (default: false)
    pub parallel_apply: bool,
    /// Set of changed files (absolute paths). `None` means "all units changed".
    /// Only consulted by the `Gha` output format.
    pub changed_files: Option<HashSet<PathBuf>>,
    /// For `Gha` output: drop units where `changed == false`.
    pub gha_filter_unchanged: bool,
    /// When filtering unchanged units in `Gha` output, cascade to include
    /// downstream dependents (BFS over the reverse dependency graph).
    pub cascade_unchanged: bool,
    /// Optional max layer count for --format gha. If Some(N), generate_gha errors
    /// if the DAG has any unit with layer >= N (i.e., needs more than N buckets).
    pub gha_max_layers: Option<u32>,
    /// For `Gha` output: split layers holding more than this many matrix cells
    /// into consecutive layers. `0` disables splitting.
    pub gha_max_units_per_layer: u32,
    /// For `Gha` output: units packed into one matrix cell. `1` emits one cell
    /// per unit, the flat entry shape.
    pub gha_units_per_job: u32,
    /// For `Gha` output: absolute directories dropped after change detection, so
    /// a change in an excluded unit still selects its dependents.
    pub gha_excluded_dirs: HashSet<String>,
    /// For `Gha` output: ignore layers and pack cells across the whole selection.
    pub gha_flat: bool,
    /// For flat `Gha` output: grow cells beyond `gha_units_per_job` until at most
    /// this many remain. Always emits the batched entry shape.
    pub gha_max_jobs: Option<u32>,
    /// For `Gha` output: tag entries with `skip` and emit a placeholder when none remain.
    pub gha_empty_entry: bool,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            base_dir: None,
            terraform_version: None,
            workflow: Some("terragrunt".to_string()),
            workspace: Some("default".to_string()),
            include_self_in_watch: true,
            autoplan_enabled: true,
            automerge: false,
            parallel_apply: false,
            changed_files: None,
            gha_filter_unchanged: false,
            cascade_unchanged: true,
            gha_max_layers: None,
            gha_max_units_per_layer: DEFAULT_MAX_UNITS_PER_LAYER,
            gha_units_per_job: 1,
            gha_excluded_dirs: HashSet::new(),
            gha_flat: false,
            gha_max_jobs: None,
            gha_empty_entry: false,
        }
    }
}

/// GitHub Actions caps a matrix at 256 jobs per workflow run.
pub const DEFAULT_MAX_UNITS_PER_LAYER: u32 = 256;

#[derive(Error, Debug)]
pub enum OutputError {
    #[error("JSON serialization failed: {0}")]
    JsonError(#[from] serde_json::Error),
    #[error("YAML serialization failed: {0}")]
    YamlError(#[from] yaml_serde::Error),
    #[error(
        "DAG has {found} layers but --max-layers is {max}; add more layer-jobs to your workflow or flatten the DAG"
    )]
    MaxLayersExceeded {
        found: u32,
        max: u32,
    },
    #[error(
        "DAG has {found} layers after splitting layers wider than {max_units_per_layer} units but --max-layers is {max}; add more layer-jobs to your workflow or raise --max-units-per-layer"
    )]
    MaxLayersExceededAfterSplit {
        found: u32,
        max: u32,
        max_units_per_layer: u32,
    },
}

/// Convert a path to relative form if a base directory is provided
fn make_relative(path: &camino::Utf8Path, base_dir: Option<&camino::Utf8Path>) -> String {
    match base_dir {
        Some(base) => path.strip_prefix(base).map(|p| p.to_string()).unwrap_or_else(|_| path.to_string()),
        None => path.to_string(),
    }
}

/// Derive a project name from a relative directory path.
///
/// Simply replaces slashes and backslashes with underscores.
/// This matches the behavior of terragrunt-atlantis-config.
///
/// Examples:
/// - "alarm_topic" -> "alarm_topic"
/// - "apps/pass/ecs_service" -> "apps_pass_ecs_service"
/// - "live/prod/vpc" -> "live_prod_vpc"
fn derive_name_from_dir(relative_dir: &str) -> String {
    relative_dir.replace(['/', '\\'], "_")
}

/// Readable form of a unit path, without the directories Terragrunt generates.
fn label_from_dir(relative_dir: &str) -> String {
    let parts: Vec<&str> = relative_dir.split('/').filter(|part| *part != ".terragrunt-stack").collect();
    parts.join("/")
}

/// Convert a dependency path (absolute) to a dependency name using base_dir.
///
/// Dependencies are stored as absolute paths in Project.project_dependencies.
/// This function converts them to names by making them relative to base_dir
/// and then deriving a name from the relative path.
///
/// If base_dir is None, tries to use the path as-is.
fn dependency_path_to_name(dep_path: &str, base_dir: Option<&camino::Utf8Path>) -> String {
    let dep_path_buf = Utf8PathBuf::from(dep_path);
    let relative = make_relative(&dep_path_buf, base_dir);
    derive_name_from_dir(&relative)
}

/// Generic output format for JSON/YAML
#[derive(Serialize)]
struct GenericOutput {
    projects: Vec<GenericProject>,
}

#[derive(Serialize)]
struct GenericProject {
    name: String,
    dir: String,
    dependencies: Vec<String>,
    watch_files: Vec<String>,
}

/// Atlantis output format
#[derive(Serialize)]
struct AtlantisOutput {
    version: u8,
    automerge: bool,
    parallel_plan: bool,
    parallel_apply: bool,
    projects: Vec<AtlantisProject>,
}

#[derive(Serialize)]
struct AtlantisProject {
    name: String,
    dir: String,
    workspace: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    terraform_version: Option<String>,
    workflow: String,
    autoplan: AtlantisAutoplan,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    depends_on: Vec<String>,
    execution_order_group: u32,
}

#[derive(Serialize)]
struct AtlantisAutoplan {
    when_modified: Vec<String>,
    enabled: bool,
}

/// GitHub Actions / Forgejo Actions matrix output.
/// Consumed by `${{ fromJSON(...) }}` from a downstream `terragrunt` job.
#[derive(Serialize)]
struct GhaOutput {
    include: Vec<GhaProject>,
}

/// One matrix cell. With the default `--units-per-job 1` a cell is a single
/// unit and carries `working-directory`/`dependencies` directly. Above 1 those
/// scalars stop being meaningful, so every cell carries a `units` list instead
/// and the two are omitted; the shape is decided by the flag, not per cell, so
/// consumers never see a matrix with heterogeneous keys.
#[derive(Serialize)]
struct GhaProject {
    name: String,
    label: String,
    #[serde(rename = "working-directory", skip_serializing_if = "Option::is_none")]
    working_directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dependencies: Option<Vec<String>>,
    layer: u32,
    changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    units: Option<Vec<GhaUnit>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    skip: Option<bool>,
    /// Selected units dropped by `--exclude`, on the placeholder only.
    #[serde(skip_serializing_if = "Option::is_none")]
    excluded: Option<usize>,
}

/// One unit inside a batched cell.
#[derive(Serialize)]
struct GhaUnit {
    name: String,
    label: String,
    #[serde(rename = "working-directory")]
    working_directory: String,
    /// Omitted from flat matrices, where nothing is ordered and the lists can
    /// push a large matrix past the job output limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    dependencies: Option<Vec<String>>,
    changed: bool,
}

/// Digger output format
#[derive(Serialize)]
struct DiggerOutput {
    projects: Vec<DiggerProject>,
}

#[derive(Serialize)]
struct DiggerProject {
    name: String,
    dir: String,
    workspace: String,
    terragrunt: bool,
    workflow: String,
    include_patterns: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    depends_on: Vec<String>,
    layer: u32,
}

/// Convert a Project to GenericProject format
fn to_generic_project(project: &Project, config: &OutputConfig) -> GenericProject {
    let dir = make_relative(&project.dir, config.base_dir.as_deref());
    let name = derive_name_from_dir(&dir);

    // Convert dependency paths to names
    let dependencies: Vec<String> = project
        .project_dependencies
        .iter()
        .map(|dep_path| dependency_path_to_name(dep_path, config.base_dir.as_deref()))
        .collect();

    GenericProject {
        name,
        dir,
        dependencies,
        watch_files: project.watch_files.iter().map(|f| make_relative(f, config.base_dir.as_deref())).collect(),
    }
}

/// Generate JSON output
fn generate_json(projects: &[Project], config: &OutputConfig) -> Result<String, OutputError> {
    let output = GenericOutput {
        projects: projects.iter().map(|p| to_generic_project(p, config)).collect(),
    };
    Ok(serde_json::to_string_pretty(&output)?)
}

/// Generate YAML output
fn generate_yaml(projects: &[Project], config: &OutputConfig) -> Result<String, OutputError> {
    let output = GenericOutput {
        projects: projects.iter().map(|p| to_generic_project(p, config)).collect(),
    };
    Ok(yaml_serde::to_string(&output)?)
}

/// Check if a path looks like a directory (no file extension).
/// Used to detect terraform module source paths which need glob patterns.
pub(crate) fn looks_like_directory(path: &camino::Utf8Path) -> bool {
    // Get the last component of the path
    if let Some(file_name) = path.file_name() {
        // If it has no extension or doesn't contain a dot, it's likely a directory
        // Common file extensions we expect: .hcl, .tf, .yaml, .yml, .json, .tfvars
        !file_name.contains('.')
    } else {
        // No file name means it's a root path or similar
        true
    }
}

/// Convert a watch file path to the appropriate pattern for CI tools.
/// For directories (terraform modules), adds /**/*.tf glob pattern.
fn to_watch_pattern(relative_path: String, watch: &camino::Utf8Path) -> String {
    // Check if this looks like a directory (terraform module source)
    // by checking if it has no file extension
    let path = camino::Utf8Path::new(&relative_path);
    if !relative_path.contains(['*', '?', '[']) && looks_like_directory(path) && !watch.is_file() {
        format!("{}/**/*.tf", relative_path)
    } else {
        relative_path
    }
}

/// Compute relative path from one directory to another file/directory.
/// Returns a path that, when resolved from `from_dir`, reaches `to_path`.
pub(crate) fn compute_relative_path(from_dir: &camino::Utf8Path, to_path: &camino::Utf8Path) -> String {
    // Try to find common ancestor and compute relative path
    let from_components: Vec<_> = from_dir.components().collect();
    let to_components: Vec<_> = to_path.components().collect();

    // Find common prefix length
    let common_len = from_components.iter().zip(to_components.iter()).take_while(|(a, b)| a == b).count();

    // Number of ".." needed to go up from from_dir to common ancestor
    let ups = from_components.len() - common_len;

    // Remaining path from common ancestor to to_path
    let remaining: Vec<_> = to_components[common_len..].iter().collect();

    let mut result = String::new();

    // Add ".." for each level we need to go up
    for i in 0..ups {
        if i > 0 {
            result.push('/');
        }
        result.push_str("..");
    }

    // Add remaining path components
    for component in remaining {
        if !result.is_empty() {
            result.push('/');
        }
        result.push_str(component.as_str());
    }

    if result.is_empty() {
        ".".to_string()
    } else {
        result
    }
}

/// Generate Atlantis YAML output
fn generate_atlantis(projects: &[Project], config: &OutputConfig) -> Result<String, OutputError> {
    // Compute layers using internal project names
    let layers = compute_layers(projects, config.base_dir.as_ref());

    // Build a mapping from internal name to relative-dir-based name
    let mut name_mapping: HashMap<String, String> = HashMap::new();
    for p in projects {
        let dir = make_relative(&p.dir, config.base_dir.as_deref());
        let new_name = derive_name_from_dir(&dir);
        name_mapping.insert(p.name.clone(), new_name);
    }

    let atlantis_projects: Vec<AtlantisProject> = projects
        .iter()
        .map(|p| {
            let dir = make_relative(&p.dir, config.base_dir.as_deref());
            // Derive name from relative dir (not from processor's name)
            let name = derive_name_from_dir(&dir);

            let mut when_modified: Vec<String> = vec![];

            if config.include_self_in_watch {
                // Self-references use simple glob patterns (relative to project dir)
                when_modified.push("**/*.hcl".to_string());
                when_modified.push("**/*.tf".to_string());
            }

            // For watch files, compute paths relative to the PROJECT directory
            // Atlantis evaluates when_modified relative to the project dir
            for watch_file in &p.watch_files {
                let relative_to_project = compute_relative_path(&p.dir, watch_file);
                // For directories (terraform modules), add /**/*.tf pattern
                let pattern = to_watch_pattern(relative_to_project, watch_file);
                when_modified.push(pattern);
            }

            // Get layer using internal name, default to 0 if not found
            let layer = layers.get(&p.name).copied().unwrap_or(0);
            // Convert dependency paths to names
            let depends_on: Vec<String> = p
                .project_dependencies
                .iter()
                .map(|dep_path| dependency_path_to_name(dep_path, config.base_dir.as_deref()))
                .collect();

            AtlantisProject {
                name: name.clone(),
                dir,
                // Workspace defaults to name if not overridden
                workspace: config.workspace.clone().unwrap_or_else(|| name.clone()),
                terraform_version: config.terraform_version.clone(),
                workflow: config.workflow.clone().unwrap_or_else(|| "terragrunt".to_string()),
                autoplan: AtlantisAutoplan {
                    when_modified,
                    enabled: config.autoplan_enabled,
                },
                depends_on,
                execution_order_group: layer,
            }
        })
        .collect();

    let output = AtlantisOutput {
        version: 3,
        automerge: config.automerge,
        parallel_plan: true,
        parallel_apply: config.parallel_apply,
        projects: atlantis_projects,
    };

    Ok(yaml_serde::to_string(&output)?)
}

/// Generate Digger YAML output
fn generate_digger(projects: &[Project], config: &OutputConfig) -> Result<String, OutputError> {
    // Compute layers using internal project names
    let layers = compute_layers(projects, config.base_dir.as_ref());

    let digger_projects: Vec<DiggerProject> = projects
        .iter()
        .map(|p| {
            let dir = make_relative(&p.dir, config.base_dir.as_deref());
            // Derive name from relative dir (not from processor's name)
            let name = derive_name_from_dir(&dir);

            let mut include_patterns: Vec<String> = vec![];

            if config.include_self_in_watch {
                // Self-reference uses ./** (relative to project dir)
                include_patterns.push("./**".to_string());
            }

            // For watch files, compute paths relative to the PROJECT directory
            // Digger resolves patterns starting with . or .. relative to project dir
            for watch_file in &p.watch_files {
                let relative_to_project = compute_relative_path(&p.dir, watch_file);
                // For directories (terraform modules), add /**/*.tf pattern
                let with_glob = to_watch_pattern(relative_to_project, watch_file);
                // Ensure path starts with ../ for Digger to resolve it from project dir
                let pattern = if with_glob.starts_with("..") {
                    with_glob
                } else {
                    // If it's in the same dir or below, prefix with ./
                    format!("./{}", with_glob)
                };
                include_patterns.push(pattern);
            }

            // Get layer using internal name, default to 0 if not found
            let layer = layers.get(&p.name).copied().unwrap_or(0);

            // Convert dependency paths to names
            let depends_on: Vec<String> = p
                .project_dependencies
                .iter()
                .map(|dep_path| dependency_path_to_name(dep_path, config.base_dir.as_deref()))
                .collect();

            DiggerProject {
                name: name.clone(),
                dir,
                // Workspace defaults to name if not overridden
                workspace: config.workspace.clone().unwrap_or_else(|| name.clone()),
                terragrunt: true,
                workflow: config.workflow.clone().unwrap_or_else(|| "default".to_string()),
                include_patterns,
                depends_on,
                layer,
            }
        })
        .collect();

    let output = DiggerOutput {
        projects: digger_projects,
    };

    Ok(yaml_serde::to_string(&output)?)
}

/// Generate GitHub Actions / Forgejo Actions matrix output.
///
/// Output is a compact JSON object with a single `include` array; downstream
/// jobs consume it via `${{ fromJSON(...) }}` as a matrix. Each entry carries
/// the unit name, working directory, derived dependency names, DAG layer, and
/// a `changed` flag computed from Git files and exact stack unit directories.
/// Returns an error when the configured layer limit is exceeded.
pub fn generate_gha(
    projects: &[Project],
    config: &OutputConfig,
    units: &HashSet<String>,
) -> Result<String, OutputError> {
    // Compute changed set once. When `cascade_unchanged` is set, dependents of
    // changed units are pulled in via DAG-edge propagation; otherwise only the
    // directly-changed seed set is returned.
    let changed_units: Option<HashSet<String>> = config
        .changed_files
        .as_ref()
        .map(|set| compute_changed_units_with_inputs(projects, set, units, config.cascade_unchanged));

    // Drop unchanged units *before* assigning layers. Computing layers over the
    // full DAG and filtering afterwards leaves gaps: a changed sink keeps its
    // full-graph index and waits on layers that have no work left in them, and
    // the `gha_max_layers` cap ends up measured against the unfiltered depth.
    let retained: Vec<&Project> = match (config.gha_filter_unchanged, &changed_units) {
        (true, Some(set)) => projects.iter().filter(|p| set.contains(p.dir.as_str())).collect(),
        _ => projects.iter().collect(),
    };

    let (excluded, retained): (Vec<&Project>, Vec<&Project>) =
        retained.into_iter().partition(|p| config.gha_excluded_dirs.contains(p.dir.as_str()));
    if !excluded.is_empty() {
        eprintln!("Excluded {} selected units:", excluded.len());
        for project in &excluded {
            eprintln!("  {}", make_relative(&project.dir, config.base_dir.as_deref()));
        }
    }

    let layers = if config.gha_flat {
        HashMap::new()
    } else {
        compute_layers_of(&retained)
    };

    // Batch and split before the `gha_max_layers` check: splitting adds depth,
    // so a cap measured beforehand would pass and then emit more layers than
    // the consumer has jobs for.
    let depth_before_split = layer_depth(&layers);
    let (units_per_job, max_per_layer) = if config.gha_flat {
        let needed = config.gha_max_jobs.map_or(1, |max| retained.len().div_ceil(max.max(1) as usize) as u32);
        (config.gha_units_per_job.max(needed), 0)
    } else {
        (config.gha_units_per_job, config.gha_max_units_per_layer)
    };
    let cells = assign_cells(&retained, &layers, units_per_job, max_per_layer);
    let depth = cells.iter().map(|(layer, _)| *layer).max().map(|m| m + 1).unwrap_or(0);

    let describe = |p: &Project| {
        let dir = make_relative(&p.dir, config.base_dir.as_deref());
        GhaUnit {
            name: derive_name_from_dir(&dir),
            label: label_from_dir(&dir),
            dependencies: (!config.gha_flat).then(|| {
                p.project_dependencies
                    .iter()
                    .map(|dep_path| dependency_path_to_name(dep_path, config.base_dir.as_deref()))
                    .collect()
            }),
            changed: changed_units.as_ref().is_none_or(|set| set.contains(p.dir.as_str())),
            working_directory: dir,
        }
    };

    let batched = config.gha_units_per_job > 1 || (config.gha_flat && config.gha_max_jobs.is_some());
    let skip = config.gha_empty_entry.then_some(false);
    let mut entries: Vec<GhaProject> = cells
        .into_iter()
        .map(|(layer, units)| {
            let mut described: Vec<GhaUnit> = units.iter().map(|p| describe(p)).collect();
            let changed = described.iter().any(|u| u.changed);

            if !batched {
                // One unit per cell: today's flat shape.
                let only = described.remove(0);
                return GhaProject {
                    name: only.name,
                    label: only.label,
                    working_directory: Some(only.working_directory),
                    dependencies: only.dependencies,
                    layer,
                    changed,
                    units: None,
                    skip,
                    excluded: None,
                };
            }

            // `name` is only a job label here; the units carry the real data.
            let title = |field: fn(&GhaUnit) -> &str| match described.as_slice() {
                [only] => field(only).to_string(),
                [first, rest @ ..] => format!("{} (+{} more)", field(first), rest.len()),
                [] => String::new(),
            };
            GhaProject {
                name: title(|unit| &unit.name),
                label: title(|unit| &unit.label),
                working_directory: None,
                dependencies: None,
                layer,
                changed,
                units: Some(described),
                skip,
                excluded: None,
            }
        })
        .collect();

    // Forgejo never finishes a job whose matrix is empty.
    if entries.is_empty() && config.gha_empty_entry {
        entries.push(GhaProject {
            name: "no-units".into(),
            label: "no-units".into(),
            working_directory: (!batched).then(String::new),
            dependencies: (!batched && !config.gha_flat).then(Vec::new),
            layer: 0,
            changed: false,
            units: batched.then(Vec::new),
            skip: Some(true),
            excluded: Some(excluded.len()),
        });
    }

    if let Some(max) = config.gha_max_layers
        && depth > max
    {
        return Err(if depth > depth_before_split {
            OutputError::MaxLayersExceededAfterSplit {
                found: depth,
                max,
                max_units_per_layer: config.gha_max_units_per_layer,
            }
        } else {
            OutputError::MaxLayersExceeded {
                found: depth,
                max,
            }
        });
    }

    let output = GhaOutput {
        include: entries,
    };

    // Compact JSON: matrices live inside YAML strings, so avoid pretty-printing.
    Ok(serde_json::to_string(&output)?)
}

/// Generate output in the specified format
pub fn generate_output(
    projects: &[Project],
    format: OutputFormat,
    config: &OutputConfig,
) -> Result<String, OutputError> {
    match format {
        OutputFormat::Json => generate_json(projects, config),
        OutputFormat::Yaml => generate_yaml(projects, config),
        OutputFormat::Atlantis => generate_atlantis(projects, config),
        OutputFormat::Digger => generate_digger(projects, config),
        OutputFormat::Gha => generate_gha(projects, config, &HashSet::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8Path;

    fn sample_projects() -> Vec<Project> {
        vec![
            Project {
                name: "prod_vpc".to_string(),
                dir: Utf8PathBuf::from("/repo/live/prod/vpc"),
                // Dependencies are now absolute paths
                project_dependencies: vec!["/repo/live/prod/network".to_string()],
                watch_files: vec![
                    Utf8PathBuf::from("/repo/live/common/root.hcl"),
                    Utf8PathBuf::from("/repo/modules/vpc/main.tf"),
                ],
                has_terraform_source: true,
            },
            Project {
                name: "prod_app".to_string(),
                dir: Utf8PathBuf::from("/repo/live/prod/app"),
                // Dependencies are now absolute paths
                project_dependencies: vec!["/repo/live/prod/vpc".to_string(), "/repo/live/prod/rds".to_string()],
                watch_files: vec![Utf8PathBuf::from("/repo/live/common/root.hcl")],
                has_terraform_source: true,
            },
        ]
    }

    // ============== JSON Output Tests ==============

    #[test]
    fn test_output_json_basic() {
        let projects = sample_projects();
        let config = OutputConfig::default();

        let output = generate_output(&projects, OutputFormat::Json, &config).expect("should generate JSON");

        let parsed: serde_json::Value = serde_json::from_str(&output).expect("should be valid JSON");

        assert!(parsed["projects"].is_array());
        assert_eq!(parsed["projects"].as_array().unwrap().len(), 2);
        // Without base_dir, name is derived from absolute path
        assert_eq!(parsed["projects"][0]["name"], "_repo_live_prod_vpc");
        assert_eq!(parsed["projects"][0]["dir"], "/repo/live/prod/vpc");
    }

    #[test]
    fn test_output_json_with_relative_paths() {
        let projects = sample_projects();
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Json, &config).expect("should generate JSON");

        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        assert_eq!(parsed["projects"][0]["dir"], "live/prod/vpc");
        assert!(parsed["projects"][0]["watch_files"][0].as_str().unwrap().starts_with("live/"));
    }

    // ============== YAML Output Tests ==============

    #[test]
    fn test_output_yaml_basic() {
        let projects = sample_projects();
        let config = OutputConfig::default();

        let output = generate_output(&projects, OutputFormat::Yaml, &config).expect("should generate YAML");

        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).expect("should be valid YAML");

        assert!(parsed["projects"].is_sequence());
        // Without base_dir, name is derived from absolute path
        assert_eq!(parsed["projects"][0]["name"], "_repo_live_prod_vpc");
    }

    // ============== Atlantis Output Tests ==============

    #[test]
    fn test_output_atlantis_structure() {
        let projects = sample_projects();
        let config = OutputConfig {
            terraform_version: Some("v1.5.0".to_string()),
            workflow: Some("terragrunt".to_string()),
            ..Default::default()
        };

        let output =
            generate_output(&projects, OutputFormat::Atlantis, &config).expect("should generate Atlantis YAML");

        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        assert_eq!(parsed["version"], 3);
        assert_eq!(parsed["parallel_plan"], true);
        assert!(parsed["projects"].is_sequence());

        let project = &parsed["projects"][0];
        // Without base_dir, name is derived from absolute path
        assert_eq!(project["name"], "_repo_live_prod_vpc");
        assert_eq!(project["workspace"], "default");
        assert_eq!(project["workflow"], "terragrunt");

        assert!(project["autoplan"]["when_modified"].is_sequence());
        assert_eq!(project["autoplan"]["enabled"], true);
    }

    #[test]
    fn test_output_atlantis_autoplan_includes_watch_files() {
        let projects = sample_projects();
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Atlantis, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        let when_modified = parsed["projects"][0]["autoplan"]["when_modified"].as_sequence().unwrap();

        let patterns: Vec<&str> = when_modified.iter().filter_map(|v| v.as_str()).collect();

        assert!(patterns.iter().any(|p| p.contains("root.hcl")));
    }

    #[test]
    fn test_output_atlantis_depends_on() {
        let projects = sample_projects();
        let config = OutputConfig::default();

        let output = generate_output(&projects, OutputFormat::Atlantis, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        let depends_on = parsed["projects"][0]["depends_on"].as_sequence();
        assert!(depends_on.is_some());
        assert_eq!(depends_on.unwrap().len(), 1);

        let depends_on_2 = parsed["projects"][1]["depends_on"].as_sequence().unwrap();
        assert_eq!(depends_on_2.len(), 2);
    }

    // ============== Digger Output Tests ==============

    #[test]
    fn test_output_digger_structure() {
        let projects = sample_projects();
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            workflow: Some("default".to_string()),
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Digger, &config).expect("should generate Digger YAML");

        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        assert!(parsed["projects"].is_sequence());

        let project = &parsed["projects"][0];
        // With base_dir, name is derived from relative path
        assert_eq!(project["name"], "live_prod_vpc");
        assert_eq!(project["dir"], "live/prod/vpc");
        assert_eq!(project["terragrunt"], true);
        assert_eq!(project["workflow"], "default");
    }

    #[test]
    fn test_output_digger_depends_on() {
        let projects = sample_projects();
        let config = OutputConfig::default();

        let output = generate_output(&projects, OutputFormat::Digger, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        let depends_on = parsed["projects"][0]["depends_on"].as_sequence();
        assert!(depends_on.is_some());
        assert_eq!(depends_on.unwrap().len(), 1);

        let depends_on_2 = parsed["projects"][1]["depends_on"].as_sequence().unwrap();
        assert_eq!(depends_on_2.len(), 2);
    }

    #[test]
    fn test_output_digger_include_patterns() {
        let projects = sample_projects();
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            include_self_in_watch: true,
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Digger, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        let include_patterns = parsed["projects"][0]["include_patterns"].as_sequence().unwrap();

        let patterns: Vec<&str> = include_patterns.iter().filter_map(|v| v.as_str()).collect();

        // Self-reference should be ./**
        assert!(patterns.contains(&"./**"), "Expected ./** for self-reference, got {:?}", patterns);
        // Watch files should be relative to project dir with ../ prefix
        assert!(patterns.iter().any(|p| p.contains("root.hcl")), "Expected path to root.hcl, got {:?}", patterns);
    }

    #[test]
    fn test_output_digger_include_patterns_relative_to_project() {
        let projects = vec![Project {
            name: "prod_app".to_string(),
            dir: Utf8PathBuf::from("/repo/live/prod/app"),
            project_dependencies: vec![],
            watch_files: vec![Utf8PathBuf::from("/repo/root.hcl"), Utf8PathBuf::from("/repo/live/common.hcl")],
            has_terraform_source: true,
        }];
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            include_self_in_watch: true,
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Digger, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        let include_patterns = parsed["projects"][0]["include_patterns"].as_sequence().unwrap();

        let patterns: Vec<&str> = include_patterns.iter().filter_map(|v| v.as_str()).collect();

        // Paths should be relative to project dir with ../ prefix for Digger
        assert!(patterns.contains(&"../../../root.hcl"), "Expected ../../../root.hcl, got {:?}", patterns);
        assert!(patterns.contains(&"../../common.hcl"), "Expected ../../common.hcl, got {:?}", patterns);
    }

    // ============== Edge Cases ==============

    #[test]
    fn test_output_empty_projects() {
        let projects: Vec<Project> = vec![];
        let config = OutputConfig::default();

        for format in [OutputFormat::Json, OutputFormat::Yaml, OutputFormat::Atlantis, OutputFormat::Digger] {
            let output = generate_output(&projects, format, &config);
            assert!(output.is_ok(), "Format {:?} should handle empty projects", format);
        }
    }

    #[test]
    fn test_output_project_no_dependencies() {
        let projects = vec![Project {
            name: "standalone".to_string(),
            dir: Utf8PathBuf::from("/repo/standalone"),
            project_dependencies: vec![],
            watch_files: vec![],
            has_terraform_source: true,
        }];
        let config = OutputConfig::default();

        let output = generate_output(&projects, OutputFormat::Digger, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        let depends_on = &parsed["projects"][0]["depends_on"];
        assert!(depends_on.is_null() || depends_on.as_sequence().map(|s| s.is_empty()).unwrap_or(true));
    }

    // ============== Generated Project Report Tests ==============

    #[test]
    fn test_report_orders_by_layer_then_path() {
        let projects = vec![
            linkage_project("roles", "/root/vault/roles", &["/root/vault/backends", "/root/vault/policies"]),
            linkage_project("policies", "/root/vault/policies", &[]),
            linkage_project("backends", "/root/vault/backends", &[]),
        ];

        let report = report_generated_projects(&projects, Utf8Path::new("/root"));

        let order: Vec<(&str, u32)> = report.iter().map(|r| (r.dir.as_str(), r.layer)).collect();
        assert_eq!(order, vec![("vault/backends", 0), ("vault/policies", 0), ("vault/roles", 1)]);

        // Paths are root-relative and dependencies sorted for stable output.
        assert_eq!(report[2].dependencies, vec!["vault/backends", "vault/policies"]);
    }

    /// Dependencies dropped by layering must not appear as if they ordered
    /// anything; `analyze_dependency_linkage` is what surfaces those.
    #[test]
    fn test_report_omits_dependencies_outside_the_emitted_set() {
        let projects =
            vec![linkage_project("roles", "/root/vault/roles", &["/modules/vault/backends", "/root/vault/policies"])];

        let report = report_generated_projects(&projects, Utf8Path::new("/root"));

        assert_eq!(report.len(), 1);
        assert!(report[0].dependencies.is_empty(), "unexpected deps: {:?}", report[0].dependencies);
    }

    #[test]
    fn test_report_keeps_absolute_path_outside_root() {
        let projects = vec![linkage_project("stray", "/elsewhere/unit", &[])];

        let report = report_generated_projects(&projects, Utf8Path::new("/root"));

        assert_eq!(report[0].dir, "/elsewhere/unit");
    }

    #[test]
    fn test_report_empty_project_set() {
        assert!(report_generated_projects(&[], Utf8Path::new("/root")).is_empty());
    }

    // ============== Dependency Linkage Tests ==============

    fn linkage_project(name: &str, dir: &str, deps: &[&str]) -> Project {
        Project {
            name: name.to_string(),
            dir: Utf8PathBuf::from(dir),
            project_dependencies: deps.iter().map(|d| d.to_string()).collect(),
            watch_files: vec![],
            has_terraform_source: true,
        }
    }

    #[test]
    fn test_linkage_all_edges_resolved() {
        let projects = vec![linkage_project("a", "/stack/a", &[]), linkage_project("b", "/stack/b", &["/stack/a"])];

        let linkage = analyze_dependency_linkage(&projects);

        assert_eq!(linkage.resolved, 1);
        assert!(linkage.dangling.is_empty());
        assert!(!linkage.is_fully_collapsed());
    }

    /// The #48 shape: every dependency names a module source rather than a
    /// sibling unit, so layering has no edges and flattens to layer 0.
    #[test]
    fn test_linkage_detects_full_collapse() {
        let projects = vec![
            linkage_project("backends", "/stack/.terragrunt-stack/backends", &[]),
            linkage_project("roles", "/stack/.terragrunt-stack/roles", &["/modules/vault/auth/backends"]),
        ];

        let linkage = analyze_dependency_linkage(&projects);

        assert_eq!(linkage.resolved, 0);
        assert_eq!(linkage.dangling.len(), 1);
        assert_eq!(linkage.dangling[0].project, "roles");
        assert_eq!(linkage.dangling[0].project_dir, "/stack/.terragrunt-stack/roles");
        assert_eq!(linkage.dangling[0].target, "/modules/vault/auth/backends");
        assert!(linkage.is_fully_collapsed());

        // Confirms the collapse the guard is there to catch.
        let layers = compute_layers(&projects, None);
        assert_eq!(layers.get("roles"), Some(&0));
    }

    /// A filtered-out dependency target dangles legitimately, so a partially
    /// linked graph must not trip the collapse guard.
    #[test]
    fn test_linkage_partial_is_not_collapse() {
        let projects = vec![
            linkage_project("a", "/stack/a", &[]),
            linkage_project("b", "/stack/b", &["/stack/a"]),
            linkage_project("c", "/stack/c", &["/stack/filtered-out"]),
        ];

        let linkage = analyze_dependency_linkage(&projects);

        assert_eq!(linkage.resolved, 1);
        assert_eq!(linkage.dangling.len(), 1);
        assert!(!linkage.is_fully_collapsed());
    }

    #[test]
    fn test_linkage_no_declared_dependencies_is_not_collapse() {
        let projects = vec![linkage_project("a", "/stack/a", &[]), linkage_project("b", "/stack/b", &[])];

        let linkage = analyze_dependency_linkage(&projects);

        assert!(linkage.dangling.is_empty());
        assert!(!linkage.is_fully_collapsed());
    }

    // ============== Layer Computation Tests ==============

    #[test]
    fn test_compute_layers_no_deps() {
        let projects = vec![
            Project {
                name: "a".to_string(),
                dir: Utf8PathBuf::from("/a"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "b".to_string(),
                dir: Utf8PathBuf::from("/b"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
        ];

        let layers = compute_layers(&projects, None);

        assert_eq!(layers.get("a"), Some(&0));
        assert_eq!(layers.get("b"), Some(&0));
    }

    #[test]
    fn test_compute_layers_chain() {
        // a -> b -> c (chain dependency)
        // Dependencies are now absolute paths
        let projects = vec![
            Project {
                name: "a".to_string(),
                dir: Utf8PathBuf::from("/a"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "b".to_string(),
                dir: Utf8PathBuf::from("/b"),
                project_dependencies: vec!["/a".to_string()], // Absolute path
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "c".to_string(),
                dir: Utf8PathBuf::from("/c"),
                project_dependencies: vec!["/b".to_string()], // Absolute path
                watch_files: vec![],
                has_terraform_source: true,
            },
        ];

        let layers = compute_layers(&projects, None);

        assert_eq!(layers.get("a"), Some(&0));
        assert_eq!(layers.get("b"), Some(&1));
        assert_eq!(layers.get("c"), Some(&2));
    }

    #[test]
    fn test_compute_layers_diamond() {
        //     a
        //    / \
        //   b   c
        //    \ /
        //     d
        // Dependencies are now absolute paths
        let projects = vec![
            Project {
                name: "a".to_string(),
                dir: Utf8PathBuf::from("/a"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "b".to_string(),
                dir: Utf8PathBuf::from("/b"),
                project_dependencies: vec!["/a".to_string()],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "c".to_string(),
                dir: Utf8PathBuf::from("/c"),
                project_dependencies: vec!["/a".to_string()],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "d".to_string(),
                dir: Utf8PathBuf::from("/d"),
                project_dependencies: vec!["/b".to_string(), "/c".to_string()],
                watch_files: vec![],
                has_terraform_source: true,
            },
        ];

        let layers = compute_layers(&projects, None);

        assert_eq!(layers.get("a"), Some(&0));
        assert_eq!(layers.get("b"), Some(&1));
        assert_eq!(layers.get("c"), Some(&1)); // Same layer as b (parallel)
        assert_eq!(layers.get("d"), Some(&2));
    }

    #[test]
    fn test_compute_layers_unknown_dependencies() {
        // Project with dependency on non-existent project
        // Dependencies are now absolute paths
        let projects = vec![
            Project {
                name: "a".to_string(),
                dir: Utf8PathBuf::from("/a"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "b".to_string(),
                dir: Utf8PathBuf::from("/b"),
                project_dependencies: vec!["/a".to_string(), "/nonexistent".to_string()],
                watch_files: vec![],
                has_terraform_source: true,
            },
        ];

        let layers = compute_layers(&projects, None);

        // Unknown dependencies should be ignored
        assert_eq!(layers.get("a"), Some(&0));
        assert_eq!(layers.get("b"), Some(&1));
    }

    #[test]
    fn test_output_atlantis_execution_order_group() {
        let projects = vec![
            Project {
                name: "vpc".to_string(),
                dir: Utf8PathBuf::from("/repo/vpc"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "app".to_string(),
                dir: Utf8PathBuf::from("/repo/app"),
                project_dependencies: vec!["/repo/vpc".to_string()], // Absolute path
                watch_files: vec![],
                has_terraform_source: true,
            },
        ];
        let config = OutputConfig::default();

        let output = generate_output(&projects, OutputFormat::Atlantis, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        // vpc should be group 0, app should be group 1
        // Without base_dir, names are derived from absolute paths
        let vpc = parsed["projects"].as_sequence().unwrap().iter().find(|p| p["name"] == "_repo_vpc").unwrap();
        let app = parsed["projects"].as_sequence().unwrap().iter().find(|p| p["name"] == "_repo_app").unwrap();

        assert_eq!(vpc["execution_order_group"], 0);
        assert_eq!(app["execution_order_group"], 1);
    }

    #[test]
    fn test_output_digger_layer() {
        let projects = vec![
            Project {
                name: "vpc".to_string(),
                dir: Utf8PathBuf::from("/repo/vpc"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "app".to_string(),
                dir: Utf8PathBuf::from("/repo/app"),
                project_dependencies: vec!["/repo/vpc".to_string()], // Absolute path
                watch_files: vec![],
                has_terraform_source: true,
            },
        ];
        let config = OutputConfig::default();

        let output = generate_output(&projects, OutputFormat::Digger, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        // Without base_dir, names are derived from absolute paths
        let vpc = parsed["projects"].as_sequence().unwrap().iter().find(|p| p["name"] == "_repo_vpc").unwrap();
        let app = parsed["projects"].as_sequence().unwrap().iter().find(|p| p["name"] == "_repo_app").unwrap();

        assert_eq!(vpc["layer"], 0);
        assert_eq!(app["layer"], 1);
    }

    // ============== compute_relative_path Tests ==============

    #[test]
    fn test_compute_relative_path_sibling() {
        // From /repo/live/prod/app to /repo/live/prod/vpc
        let from = camino::Utf8Path::new("/repo/live/prod/app");
        let to = camino::Utf8Path::new("/repo/live/prod/vpc");

        assert_eq!(compute_relative_path(from, to), "../vpc");
    }

    #[test]
    fn test_compute_relative_path_up_to_root() {
        // From /repo/live/prod/app to /repo/root.hcl
        let from = camino::Utf8Path::new("/repo/live/prod/app");
        let to = camino::Utf8Path::new("/repo/root.hcl");

        assert_eq!(compute_relative_path(from, to), "../../../root.hcl");
    }

    #[test]
    fn test_compute_relative_path_nested_up() {
        // From /repo/prod/us-east-1/prod/webserver-cluster to /repo/_envcommon/webserver-cluster.hcl
        let from = camino::Utf8Path::new("/repo/prod/us-east-1/prod/webserver-cluster");
        let to = camino::Utf8Path::new("/repo/_envcommon/webserver-cluster.hcl");

        assert_eq!(compute_relative_path(from, to), "../../../../_envcommon/webserver-cluster.hcl");
    }

    #[test]
    fn test_compute_relative_path_same_dir() {
        // From /repo/live/prod to /repo/live/prod/env.hcl
        let from = camino::Utf8Path::new("/repo/live/prod");
        let to = camino::Utf8Path::new("/repo/live/prod/env.hcl");

        assert_eq!(compute_relative_path(from, to), "env.hcl");
    }

    #[test]
    fn test_output_atlantis_when_modified_relative_to_project() {
        let projects = vec![Project {
            name: "prod_app".to_string(),
            dir: Utf8PathBuf::from("/repo/live/prod/app"),
            project_dependencies: vec![],
            watch_files: vec![Utf8PathBuf::from("/repo/root.hcl"), Utf8PathBuf::from("/repo/live/common.hcl")],
            has_terraform_source: true,
        }];
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Atlantis, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        let when_modified = parsed["projects"][0]["autoplan"]["when_modified"].as_sequence().unwrap();

        let patterns: Vec<&str> = when_modified.iter().filter_map(|v| v.as_str()).collect();

        // Paths should be relative to project dir (/repo/live/prod/app)
        assert!(patterns.contains(&"../../../root.hcl"), "Expected ../../../root.hcl, got {:?}", patterns);
        assert!(patterns.contains(&"../../common.hcl"), "Expected ../../common.hcl, got {:?}", patterns);
    }

    // ============== Project Name Derivation Tests ==============

    #[test]
    fn test_derive_name_from_relative_dir_simple() {
        // Name should be derived from relative dir path with underscores
        assert_eq!(derive_name_from_dir("alarm_topic"), "alarm_topic");
        assert_eq!(derive_name_from_dir("vpc"), "vpc");
    }

    #[test]
    fn test_derive_name_from_relative_dir_nested() {
        // Nested paths should have slashes replaced with underscores
        assert_eq!(derive_name_from_dir("apps/pass/ecs_service"), "apps_pass_ecs_service");
        assert_eq!(derive_name_from_dir("live/prod/vpc"), "live_prod_vpc");
    }

    #[test]
    fn test_derive_name_from_relative_dir_with_backslash() {
        // Handle Windows-style paths (though we use UTF-8 paths)
        assert_eq!(derive_name_from_dir("apps\\pass\\ecs_service"), "apps_pass_ecs_service");
    }

    #[test]
    fn test_atlantis_output_uses_derived_names() {
        // Test that Atlantis output uses names derived from relative dirs
        let projects = vec![
            Project {
                name: "wrong_name_from_processor".to_string(), // This should be overridden
                dir: Utf8PathBuf::from("/repo/alarm_topic"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "also_wrong".to_string(),
                dir: Utf8PathBuf::from("/repo/apps/pass/ecs_service"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
        ];
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Atlantis, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        // Check that names are derived from relative dirs, not from processor
        assert_eq!(parsed["projects"][0]["name"], "alarm_topic");
        assert_eq!(parsed["projects"][1]["name"], "apps_pass_ecs_service");
    }

    // ============== Workspace Generation Tests ==============

    #[test]
    fn test_atlantis_workspace_defaults_to_name() {
        // Without workspace override, workspace should match the name
        let projects = vec![Project {
            name: "ignored".to_string(),
            dir: Utf8PathBuf::from("/repo/alarm_topic"),
            project_dependencies: vec![],
            watch_files: vec![],
            has_terraform_source: true,
        }];
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            workspace: None, // No override
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Atlantis, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        // Workspace should match name when no override
        assert_eq!(parsed["projects"][0]["name"], "alarm_topic");
        assert_eq!(parsed["projects"][0]["workspace"], "alarm_topic");
    }

    #[test]
    fn test_atlantis_workspace_can_be_overridden() {
        // With workspace override, all projects should use the override
        let projects = vec![
            Project {
                name: "ignored".to_string(),
                dir: Utf8PathBuf::from("/repo/alarm_topic"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "ignored2".to_string(),
                dir: Utf8PathBuf::from("/repo/apps/pass"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
        ];
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            workspace: Some("production".to_string()), // Override
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Atlantis, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        // Both should use the override workspace
        assert_eq!(parsed["projects"][0]["workspace"], "production");
        assert_eq!(parsed["projects"][1]["workspace"], "production");
    }

    // ============== Atlantis Config Options Tests ==============

    #[test]
    fn test_atlantis_autoplan_can_be_disabled() {
        let projects = vec![Project {
            name: "test".to_string(),
            dir: Utf8PathBuf::from("/repo/test"),
            project_dependencies: vec![],
            watch_files: vec![],
            has_terraform_source: true,
        }];
        let config = OutputConfig {
            autoplan_enabled: false,
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Atlantis, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        assert_eq!(parsed["projects"][0]["autoplan"]["enabled"], false);
    }

    #[test]
    fn test_atlantis_autoplan_enabled_by_default() {
        let projects = vec![Project {
            name: "test".to_string(),
            dir: Utf8PathBuf::from("/repo/test"),
            project_dependencies: vec![],
            watch_files: vec![],
            has_terraform_source: true,
        }];
        let config = OutputConfig::default();

        let output = generate_output(&projects, OutputFormat::Atlantis, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        assert_eq!(parsed["projects"][0]["autoplan"]["enabled"], true);
    }

    #[test]
    fn test_atlantis_automerge_disabled_by_default() {
        let projects = vec![Project {
            name: "test".to_string(),
            dir: Utf8PathBuf::from("/repo/test"),
            project_dependencies: vec![],
            watch_files: vec![],
            has_terraform_source: true,
        }];
        let config = OutputConfig::default();

        let output = generate_output(&projects, OutputFormat::Atlantis, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        assert_eq!(parsed["automerge"], false);
    }

    #[test]
    fn test_atlantis_automerge_can_be_enabled() {
        let projects = vec![Project {
            name: "test".to_string(),
            dir: Utf8PathBuf::from("/repo/test"),
            project_dependencies: vec![],
            watch_files: vec![],
            has_terraform_source: true,
        }];
        let config = OutputConfig {
            automerge: true,
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Atlantis, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        assert_eq!(parsed["automerge"], true);
    }

    #[test]
    fn test_atlantis_parallel_apply_disabled_by_default() {
        let projects = vec![Project {
            name: "test".to_string(),
            dir: Utf8PathBuf::from("/repo/test"),
            project_dependencies: vec![],
            watch_files: vec![],
            has_terraform_source: true,
        }];
        let config = OutputConfig::default();

        let output = generate_output(&projects, OutputFormat::Atlantis, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        assert_eq!(parsed["parallel_apply"], false);
    }

    #[test]
    fn test_atlantis_parallel_apply_can_be_enabled() {
        let projects = vec![Project {
            name: "test".to_string(),
            dir: Utf8PathBuf::from("/repo/test"),
            project_dependencies: vec![],
            watch_files: vec![],
            has_terraform_source: true,
        }];
        let config = OutputConfig {
            parallel_apply: true,
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Atlantis, &config).unwrap();
        let parsed: yaml_serde::Value = yaml_serde::from_str(&output).unwrap();

        assert_eq!(parsed["parallel_apply"], true);
    }

    // ============== GHA Output Tests ==============

    /// Diamond DAG used by cascade tests: a -> b, a -> c, b/c -> d.
    fn diamond_projects() -> Vec<Project> {
        vec![
            Project {
                name: "a".to_string(),
                dir: Utf8PathBuf::from("/repo/a"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "b".to_string(),
                dir: Utf8PathBuf::from("/repo/b"),
                project_dependencies: vec!["/repo/a".to_string()],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "c".to_string(),
                dir: Utf8PathBuf::from("/repo/c"),
                project_dependencies: vec!["/repo/a".to_string()],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "d".to_string(),
                dir: Utf8PathBuf::from("/repo/d"),
                project_dependencies: vec!["/repo/b".to_string(), "/repo/c".to_string()],
                watch_files: vec![],
                has_terraform_source: true,
            },
        ]
    }

    #[test]
    fn test_gha_matrix_shape() {
        let projects = sample_projects();
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        let include = parsed["include"].as_array().expect("include must be an array");
        assert_eq!(include.len(), 2);

        for entry in include {
            assert!(entry["name"].is_string());
            assert!(entry["working-directory"].is_string());
            assert!(entry["dependencies"].is_array());
            assert!(entry["layer"].is_number());
            assert!(entry["changed"].is_boolean());
        }
    }

    #[test]
    fn test_gha_working_directory_kebab_case() {
        let projects = sample_projects();
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            ..Default::default()
        };

        let raw = generate_output(&projects, OutputFormat::Gha, &config).unwrap();

        assert!(raw.contains("\"working-directory\""), "expected kebab-case field, got: {}", raw);
        assert!(!raw.contains("\"working_directory\""), "snake_case field leaked: {}", raw);
    }

    #[test]
    fn test_gha_dependencies_use_names() {
        let projects = sample_projects();
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        let app = parsed["include"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["name"] == "live_prod_app")
            .expect("live_prod_app must be present");

        let deps: Vec<&str> = app["dependencies"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();

        assert!(deps.contains(&"live_prod_vpc"), "deps={:?}", deps);
        assert!(deps.contains(&"live_prod_rds"), "deps={:?}", deps);
        // Confirm we are not emitting raw absolute paths.
        for d in &deps {
            assert!(!d.starts_with('/'), "dependency leaked as path: {}", d);
        }
    }

    #[test]
    fn test_gha_layer_matches_compute_layers() {
        let projects = diamond_projects();
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            ..Default::default()
        };

        let expected = compute_layers(&projects, config.base_dir.as_ref());

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        for entry in parsed["include"].as_array().unwrap() {
            let name = entry["name"].as_str().unwrap();
            let internal = match name {
                "a" => "a",
                "b" => "b",
                "c" => "c",
                "d" => "d",
                other => panic!("unexpected name: {other}"),
            };
            let layer = entry["layer"].as_u64().unwrap() as u32;
            assert_eq!(layer, *expected.get(internal).unwrap(), "layer mismatch for {}", name);
        }
    }

    #[test]
    fn test_gha_changed_all_true_when_no_diff() {
        let projects = sample_projects();
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            changed_files: None,
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        for entry in parsed["include"].as_array().unwrap() {
            assert_eq!(entry["changed"], true, "entry={:?}", entry);
        }
    }

    #[test]
    fn test_gha_changed_detected_inside_dir() {
        let projects = sample_projects();
        let mut changed = HashSet::new();
        changed.insert(PathBuf::from("/repo/live/prod/vpc/terragrunt.hcl"));

        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            changed_files: Some(changed),
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        let vpc = parsed["include"].as_array().unwrap().iter().find(|e| e["name"] == "live_prod_vpc").unwrap();
        let app = parsed["include"].as_array().unwrap().iter().find(|e| e["name"] == "live_prod_app").unwrap();

        assert_eq!(vpc["changed"], true);
        // app depends on vpc; change in vpc propagates to app via the DAG.
        assert_eq!(app["changed"], true);
    }

    #[test]
    fn test_gha_changed_detected_via_watch_file() {
        let projects = sample_projects();
        let mut changed = HashSet::new();
        // sample_projects watch /repo/live/common/root.hcl on both units.
        changed.insert(PathBuf::from("/repo/live/common/root.hcl"));

        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            changed_files: Some(changed),
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        for entry in parsed["include"].as_array().unwrap() {
            assert_eq!(entry["changed"], true, "entry={:?}", entry);
        }
    }

    #[test]
    fn test_gha_changed_detected_via_module_source_dir() {
        // Watch entry without an extension ("/repo/modules/vpc") is treated as
        // a directory; any change underneath counts as a hit.
        let projects = vec![Project {
            name: "prod_vpc".to_string(),
            dir: Utf8PathBuf::from("/repo/live/prod/vpc"),
            project_dependencies: vec![],
            watch_files: vec![Utf8PathBuf::from("/repo/modules/vpc")],
            has_terraform_source: true,
        }];

        let mut changed = HashSet::new();
        changed.insert(PathBuf::from("/repo/modules/vpc/main.tf"));

        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            changed_files: Some(changed),
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        assert_eq!(parsed["include"][0]["changed"], true);
    }

    #[test]
    fn test_gha_filter_unchanged_drops_unchanged() {
        let projects = sample_projects();
        let mut changed = HashSet::new();
        // `app` is a DAG sink in sample_projects: nothing depends on it, so a
        // change inside `app/` flags only `app` and the other unit is dropped.
        changed.insert(PathBuf::from("/repo/live/prod/app/terragrunt.hcl"));

        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            changed_files: Some(changed),
            gha_filter_unchanged: true,
            cascade_unchanged: false,
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        let names: Vec<&str> =
            parsed["include"].as_array().unwrap().iter().filter_map(|e| e["name"].as_str()).collect();

        assert_eq!(names, vec!["live_prod_app"]);
    }

    #[test]
    fn test_gha_filter_unchanged_with_cascade() {
        // Diamond: change root `a` and cascade. Should include a, b, c, d.
        let projects = diamond_projects();
        let mut changed = HashSet::new();
        changed.insert(PathBuf::from("/repo/a/terragrunt.hcl"));

        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            changed_files: Some(changed),
            gha_filter_unchanged: true,
            cascade_unchanged: true,
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        let mut names: Vec<&str> =
            parsed["include"].as_array().unwrap().iter().filter_map(|e| e["name"].as_str()).collect();
        names.sort();

        assert_eq!(names, vec!["a", "b", "c", "d"]);
    }

    #[test]
    fn test_gha_changed_all_false_when_empty_diff() {
        // `Some(empty)` must mean "git ran successfully but reported no changes":
        // every unit must be `changed: false`. Distinct from `None` which means
        // "no diff requested" and marks everything as changed.
        let projects = sample_projects();
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            changed_files: Some(HashSet::new()),
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        for entry in parsed["include"].as_array().unwrap() {
            assert_eq!(entry["changed"], false, "entry={:?}", entry);
        }
    }

    #[test]
    fn test_gha_filter_unchanged_with_cycle_in_cascade_bfs() {
        // a -> b -> a (cycle) with cascade on. BFS must terminate via
        // `keep.insert` returning false for already-seen nodes.
        let projects = vec![
            Project {
                name: "a".into(),
                dir: Utf8PathBuf::from("/repo/a"),
                project_dependencies: vec!["/repo/b".into()],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "b".into(),
                dir: Utf8PathBuf::from("/repo/b"),
                project_dependencies: vec!["/repo/a".into()],
                watch_files: vec![],
                has_terraform_source: true,
            },
        ];
        let mut changed = HashSet::new();
        changed.insert(PathBuf::from("/repo/a/main.tf"));
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            changed_files: Some(changed),
            gha_filter_unchanged: true,
            cascade_unchanged: true,
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        let names: Vec<&str> =
            parsed["include"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();

        // a is the directly-changed unit; b cascades because b depends on a
        // (reverse adjacency: a -> [b]). Then b's dependent is a, already in
        // the keep set, so BFS terminates.
        assert!(names.contains(&"a"), "expected `a` in matrix, got {:?}", names);
        assert!(names.contains(&"b"), "expected `b` in matrix, got {:?}", names);
    }

    #[test]
    fn test_gha_filter_unchanged_no_cascade() {
        // Same diamond, but cascade off: only `a` remains.
        let projects = diamond_projects();
        let mut changed = HashSet::new();
        changed.insert(PathBuf::from("/repo/a/terragrunt.hcl"));

        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            changed_files: Some(changed),
            gha_filter_unchanged: true,
            cascade_unchanged: false,
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        let names: Vec<&str> =
            parsed["include"].as_array().unwrap().iter().filter_map(|e| e["name"].as_str()).collect();

        assert_eq!(names, vec!["a"]);
    }

    #[test]
    fn test_gha_filter_unchanged_renumbers_layers_densely() {
        // `prod_app` is layer 1 in the full DAG because it depends on `prod_vpc`.
        // Once `prod_vpc` is filtered out it is the only unit left, so it must be
        // renumbered to layer 0 rather than keeping its full-graph index and
        // waiting on an empty layer 0.
        let projects = sample_projects();
        let mut changed = HashSet::new();
        changed.insert(PathBuf::from("/repo/live/prod/app/terragrunt.hcl"));

        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            changed_files: Some(changed),
            gha_filter_unchanged: true,
            cascade_unchanged: false,
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        let entries = parsed["include"].as_array().unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"].as_str(), Some("live_prod_app"));
        assert_eq!(entries[0]["layer"].as_u64(), Some(0));
    }

    #[test]
    fn test_gha_filter_unchanged_cascade_preserves_relative_order() {
        // Diamond a -> {b, c} -> d. Change `b` and cascade: b and d survive,
        // a and c are dropped. Layers must compact to 0/1 while keeping d after
        // b, since d still depends on b.
        let projects = diamond_projects();
        let mut changed = HashSet::new();
        changed.insert(PathBuf::from("/repo/b/terragrunt.hcl"));

        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            changed_files: Some(changed),
            gha_filter_unchanged: true,
            cascade_unchanged: true,
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        let mut layers: Vec<(&str, u64)> = parsed["include"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["name"].as_str().unwrap(), e["layer"].as_u64().unwrap()))
            .collect();
        layers.sort();

        assert_eq!(layers, vec![("b", 0), ("d", 1)]);
    }

    #[test]
    fn test_gha_max_layers_measured_after_filtering() {
        // The full diamond spans 3 layer buckets, but filtering down to the sink
        // `d` alone leaves a single bucket. The cap applies to the filtered
        // depth, so max=1 must succeed here even though the unfiltered DAG
        // would need 3.
        let projects = diamond_projects();
        let mut changed = HashSet::new();
        changed.insert(PathBuf::from("/repo/d/terragrunt.hcl"));

        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            changed_files: Some(changed),
            gha_filter_unchanged: true,
            cascade_unchanged: false,
            gha_max_layers: Some(1),
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        let entries = parsed["include"].as_array().unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"].as_str(), Some("d"));
        assert_eq!(entries[0]["layer"].as_u64(), Some(0));
    }

    #[test]
    fn test_gha_layers_unchanged_without_filtering() {
        // Without `gha_filter_unchanged` every unit is still emitted, so layers
        // must keep their full-DAG indices even when a diff marks most of them
        // unchanged. Only filtering triggers renumbering.
        let projects = diamond_projects();
        let mut changed = HashSet::new();
        changed.insert(PathBuf::from("/repo/d/terragrunt.hcl"));

        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            changed_files: Some(changed),
            gha_filter_unchanged: false,
            cascade_unchanged: false,
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        let mut layers: Vec<(&str, u64)> = parsed["include"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["name"].as_str().unwrap(), e["layer"].as_u64().unwrap()))
            .collect();
        layers.sort();

        assert_eq!(layers, vec![("a", 0), ("b", 1), ("c", 1), ("d", 2)]);
    }

    #[test]
    fn test_gha_max_layers_within_bound() {
        // Two units, max layer index 1 (needed=2). max=5 -> succeed.
        let projects = vec![
            Project {
                name: "a".into(),
                dir: Utf8PathBuf::from("/repo/a"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "b".into(),
                dir: Utf8PathBuf::from("/repo/b"),
                project_dependencies: vec!["/repo/a".to_string()],
                watch_files: vec![],
                has_terraform_source: true,
            },
        ];
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            gha_max_layers: Some(5),
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).expect("should succeed within bound");
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        assert_eq!(parsed["include"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn test_gha_max_layers_exactly_at_bound() {
        // Two units, max layer index 1 (needed=2). max=2 -> boundary, succeed.
        let projects = vec![
            Project {
                name: "a".into(),
                dir: Utf8PathBuf::from("/repo/a"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "b".into(),
                dir: Utf8PathBuf::from("/repo/b"),
                project_dependencies: vec!["/repo/a".to_string()],
                watch_files: vec![],
                has_terraform_source: true,
            },
        ];
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            gha_max_layers: Some(2),
            ..Default::default()
        };

        let output = generate_output(&projects, OutputFormat::Gha, &config).expect("should succeed at bound");
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();

        assert_eq!(parsed["include"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn test_gha_max_layers_exceeded() {
        // Chain a -> b -> c, max layer index 2 (needed=3). max=2 -> fail.
        let projects = vec![
            Project {
                name: "a".into(),
                dir: Utf8PathBuf::from("/repo/a"),
                project_dependencies: vec![],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "b".into(),
                dir: Utf8PathBuf::from("/repo/b"),
                project_dependencies: vec!["/repo/a".to_string()],
                watch_files: vec![],
                has_terraform_source: true,
            },
            Project {
                name: "c".into(),
                dir: Utf8PathBuf::from("/repo/c"),
                project_dependencies: vec!["/repo/b".to_string()],
                watch_files: vec![],
                has_terraform_source: true,
            },
        ];
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            gha_max_layers: Some(2),
            ..Default::default()
        };

        let result = generate_output(&projects, OutputFormat::Gha, &config);

        match result {
            Err(OutputError::MaxLayersExceeded {
                found,
                max,
            }) => {
                assert_eq!(found, 3);
                assert_eq!(max, 2);
            }
            other => panic!("expected MaxLayersExceeded {{ found: 3, max: 2 }}, got {:?}", other),
        }
    }

    // ============== GHA layer splitting tests ==============

    fn unit(name: &str, deps: &[&str]) -> Project {
        Project {
            name: name.to_string(),
            dir: Utf8PathBuf::from(format!("/repo/{}", name)),
            project_dependencies: deps.iter().map(|d| format!("/repo/{}", d)).collect(),
            watch_files: vec![],
            has_terraform_source: true,
        }
    }

    /// `n` mutually independent units, all in layer 0.
    fn independent_units(n: usize) -> Vec<Project> {
        (0..n).map(|i| unit(&format!("u{:04}", i), &[])).collect()
    }

    fn gha_config(max_units_per_layer: u32) -> OutputConfig {
        OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            gha_max_units_per_layer: max_units_per_layer,
            ..Default::default()
        }
    }

    /// unit name -> layer, as emitted.
    fn emitted_layers(projects: &[Project], config: &OutputConfig) -> HashMap<String, u32> {
        let output = generate_output(projects, OutputFormat::Gha, config).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&output).unwrap();
        parsed["include"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["name"].as_str().unwrap().to_string(), e["layer"].as_u64().unwrap() as u32))
            .collect()
    }

    fn layer_sizes(layers: &HashMap<String, u32>) -> BTreeMap<u32, usize> {
        let mut sizes: BTreeMap<u32, usize> = BTreeMap::new();
        for layer in layers.values() {
            *sizes.entry(*layer).or_default() += 1;
        }
        sizes
    }

    #[test]
    fn test_gha_splits_layer_over_cap() {
        let projects = independent_units(3);

        let layers = emitted_layers(&projects, &gha_config(2));

        assert_eq!(layer_sizes(&layers), BTreeMap::from([(0, 2), (1, 1)]));
    }

    #[test]
    fn test_gha_layer_exactly_at_cap_is_not_split() {
        let projects = independent_units(2);

        let layers = emitted_layers(&projects, &gha_config(2));

        assert_eq!(layer_sizes(&layers), BTreeMap::from([(0, 2)]));
    }

    #[test]
    fn test_gha_split_shifts_higher_layers() {
        // a, b, c independent; d depends on a. Cap 2 splits layer 0 into two,
        // so d must move from layer 1 to layer 2.
        let projects = vec![unit("a", &[]), unit("b", &[]), unit("c", &[]), unit("d", &["a"])];

        let layers = emitted_layers(&projects, &gha_config(2));

        assert_eq!(layers["a"], 0);
        assert_eq!(layers["b"], 0);
        assert_eq!(layers["c"], 1);
        assert_eq!(layers["d"], 2);
    }

    #[test]
    fn test_gha_two_splits_compose() {
        // Layer 0: a1..a3, layer 1: b, layer 2: c1..c3. Cap 2 splits layers 0 and 2.
        let projects = vec![
            unit("a1", &[]),
            unit("a2", &[]),
            unit("a3", &[]),
            unit("b", &["a1"]),
            unit("c1", &["b"]),
            unit("c2", &["b"]),
            unit("c3", &["b"]),
        ];

        let layers = emitted_layers(&projects, &gha_config(2));

        assert_eq!(layers["a1"], 0);
        assert_eq!(layers["a2"], 0);
        assert_eq!(layers["a3"], 1);
        assert_eq!(layers["b"], 2);
        assert_eq!(layers["c1"], 3);
        assert_eq!(layers["c2"], 3);
        assert_eq!(layers["c3"], 4);
        // No gaps between 0 and the deepest layer.
        assert_eq!(layer_sizes(&layers).keys().copied().collect::<Vec<_>>(), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn test_gha_split_is_stable_across_runs() {
        let projects = independent_units(50);
        let config = gha_config(7);

        let first = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let second = generate_output(&projects, OutputFormat::Gha, &config).unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn test_gha_max_layers_measured_after_splitting() {
        // 5 independent units are 1 layer unsplit, 3 once split at cap 2.
        let projects = independent_units(5);
        let config = OutputConfig {
            gha_max_layers: Some(2),
            ..gha_config(2)
        };

        let result = generate_output(&projects, OutputFormat::Gha, &config);

        match result {
            Err(OutputError::MaxLayersExceededAfterSplit {
                found,
                max,
                max_units_per_layer,
            }) => {
                assert_eq!(found, 3);
                assert_eq!(max, 2);
                assert_eq!(max_units_per_layer, 2);
            }
            other => panic!("expected MaxLayersExceededAfterSplit, got {:?}", other),
        }
    }

    #[test]
    fn test_gha_default_cap_splits_wide_layer() {
        let projects = independent_units(300);
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            ..Default::default()
        };

        let layers = emitted_layers(&projects, &config);

        assert_eq!(layer_sizes(&layers), BTreeMap::from([(0, 256), (1, 44)]));
    }

    #[test]
    fn test_gha_zero_cap_disables_splitting() {
        let projects = independent_units(300);

        let layers = emitted_layers(&projects, &gha_config(0));

        assert_eq!(layer_sizes(&layers), BTreeMap::from([(0, 300)]));
    }

    // ============== GHA unit batching tests ==============

    fn gha_output(projects: &[Project], config: &OutputConfig) -> serde_json::Value {
        let output = generate_output(projects, OutputFormat::Gha, config).unwrap();
        serde_json::from_str(&output).unwrap()
    }

    #[test]
    fn test_gha_default_emits_flat_entries() {
        // The default must not change the shape existing consumers parse.
        let projects = vec![unit("a", &[])];
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            ..Default::default()
        };

        let entry = gha_output(&projects, &config)["include"][0].clone();

        assert_eq!(entry["working-directory"], "a");
        assert_eq!(entry["dependencies"], serde_json::json!([]));
        assert!(entry.get("units").is_none(), "flat entries must not carry a units list");
    }

    #[test]
    fn test_gha_batching_packs_units_into_cells() {
        // 7 units in one layer at K=3 -> cells of 3, 3, 1.
        let projects = independent_units(7);
        let config = OutputConfig {
            gha_units_per_job: 3,
            ..gha_config(0)
        };

        let entries = gha_output(&projects, &config)["include"].as_array().unwrap().clone();

        assert_eq!(entries.len(), 3);
        let widths: Vec<usize> = entries.iter().map(|e| e["units"].as_array().unwrap().len()).collect();
        assert_eq!(widths, vec![3, 3, 1]);
        // Scalars stop being meaningful once a cell holds several units.
        assert!(entries[0].get("working-directory").is_none());
        assert!(entries[0].get("dependencies").is_none());
        // Every unit is emitted exactly once, and each carries its own data.
        let mut names: Vec<String> = entries
            .iter()
            .flat_map(|e| e["units"].as_array().unwrap())
            .map(|u| u["name"].as_str().unwrap().to_string())
            .collect();
        names.sort();
        assert_eq!(names.len(), 7);
        assert_eq!(entries[0]["units"][0]["working-directory"], "u0000");
        // A single-unit cell is labelled by its unit; a fuller one says how many.
        assert_eq!(entries[0]["name"], "u0000 (+2 more)");
        assert_eq!(entries[2]["name"], "u0006");
    }

    #[test]
    fn test_gha_batching_does_not_add_depth() {
        // 300 units would split into 2 layers at the default cap; batching in
        // pairs fits them in one, which is the whole point of the flag.
        let projects = independent_units(300);
        let config = OutputConfig {
            base_dir: Some(Utf8PathBuf::from("/repo")),
            gha_units_per_job: 2,
            ..Default::default()
        };

        let entries = gha_output(&projects, &config)["include"].as_array().unwrap().clone();

        assert_eq!(entries.len(), 150);
        assert!(entries.iter().all(|e| e["layer"] == 0));
    }

    #[test]
    fn test_gha_split_cap_counts_cells_not_units() {
        // 10 units at K=2 is 5 cells; a 3-cell cap splits them into 3 + 2.
        let projects = independent_units(10);
        let config = OutputConfig {
            gha_units_per_job: 2,
            ..gha_config(3)
        };

        let entries = gha_output(&projects, &config)["include"].as_array().unwrap().clone();

        let mut cells_per_layer: BTreeMap<u64, usize> = BTreeMap::new();
        for e in &entries {
            *cells_per_layer.entry(e["layer"].as_u64().unwrap()).or_default() += 1;
        }
        assert_eq!(cells_per_layer, BTreeMap::from([(0, 3), (1, 2)]));
    }

    #[test]
    fn test_gha_batching_preserves_dependency_ordering() {
        // d depends on a; batching must never put a dependency in the same or a
        // later layer than its dependent.
        let projects = vec![unit("a", &[]), unit("b", &[]), unit("c", &[]), unit("d", &["a"])];
        let config = OutputConfig {
            gha_units_per_job: 2,
            ..gha_config(0)
        };

        let entries = gha_output(&projects, &config)["include"].as_array().unwrap().clone();

        let mut layer_of: HashMap<String, u64> = HashMap::new();
        for e in &entries {
            for u in e["units"].as_array().unwrap() {
                layer_of.insert(u["name"].as_str().unwrap().to_string(), e["layer"].as_u64().unwrap());
            }
        }
        assert!(layer_of["a"] < layer_of["d"], "a={} d={}", layer_of["a"], layer_of["d"]);
    }

    #[test]
    fn test_gha_batched_cell_is_changed_if_any_unit_changed() {
        let projects = vec![unit("a", &[]), unit("b", &[])];
        let config = OutputConfig {
            gha_units_per_job: 2,
            changed_files: Some(HashSet::from([PathBuf::from("/repo/b/terragrunt.hcl")])),
            ..gha_config(0)
        };

        let entry = gha_output(&projects, &config)["include"][0].clone();

        assert_eq!(entry["changed"], true, "cell holding a changed unit must be changed");
        assert_eq!(entry["units"][0]["changed"], false);
        assert_eq!(entry["units"][1]["changed"], true);
    }

    #[test]
    fn test_gha_batching_is_stable_across_runs() {
        let projects = independent_units(50);
        let config = OutputConfig {
            gha_units_per_job: 7,
            ..gha_config(4)
        };

        let first = generate_output(&projects, OutputFormat::Gha, &config).unwrap();
        let second = generate_output(&projects, OutputFormat::Gha, &config).unwrap();

        assert_eq!(first, second);
    }
}
