//! terragrunt-dag CLI - Generate dependency graph for terragrunt projects

mod plans;
mod report;

use camino::{Utf8Path, Utf8PathBuf};
use clap::{Parser, Subcommand, ValueEnum};
use std::collections::HashSet;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use terragrunt_dag::changes;
use terragrunt_dag::cycle::{DependencyEdge, EdgeType, analyze_cycles, detect_cycles, report_cycles};
use terragrunt_dag::discovery::discover_files;
use terragrunt_dag::output::{
    OutputConfig, OutputFormat, analyze_dependency_linkage, generate_output, report_generated_projects,
};
use terragrunt_dag::processor::{ParseCache, ProjectResult, process_all_projects};
use terragrunt_dag::project::Project;
use terragrunt_dag::stack;

#[derive(Parser)]
#[command(name = "terragrunt-dag")]
#[command(author, version, about = "Generate dependency graph for terragrunt projects")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Root directory to scan for terragrunt projects
    #[arg(global = true)]
    root: Option<Utf8PathBuf>,

    /// Output format
    #[arg(short, long, default_value = "json", value_enum, global = true)]
    format: Format,

    /// Verbose output (debug info to stderr)
    #[arg(short, long, global = true)]
    verbose: bool,

    /// Filter projects by glob pattern (e.g., 'prod/*', '**/vpc')
    #[arg(long, global = true)]
    filter: Option<String>,

    /// Base directory for relative paths in output (defaults to root)
    #[arg(long, global = true)]
    base_dir: Option<Utf8PathBuf>,

    /// Terraform version (for Atlantis output)
    #[arg(long, global = true)]
    terraform_version: Option<String>,

    /// Workflow name (for Atlantis/Digger output)
    #[arg(long, default_value = "terragrunt", global = true)]
    workflow: String,

    /// Workspace name override (for Atlantis/Digger output). If not set, uses project name.
    #[arg(long, global = true)]
    workspace: Option<String>,

    /// Enable autoplan in Atlantis output (default: true)
    #[arg(long, default_value_t = true, global = true)]
    autoplan: bool,

    /// Enable automerge in Atlantis output (default: false)
    #[arg(long, default_value_t = false, global = true)]
    automerge: bool,

    /// Enable parallel apply in Atlantis output (default: false)
    #[arg(long, default_value_t = false, global = true)]
    parallel_apply: bool,

    /// When true, dependencies cascade transitively: each unit's
    /// `project_dependencies` is flattened to include indirect deps, and for
    /// `--format gha` a change to any unit also flags its (transitive)
    /// dependents as changed. Use --no-cascade-dependencies to disable
    /// (default: true).
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set, global = true)]
    cascade_dependencies: bool,

    /// Reject cycles, evaluation failures and incomplete dependency graphs
    #[arg(long, default_value_t = false, global = true)]
    strict: bool,

    /// Base ref for change detection (e.g., "origin/main"). Runs
    /// `git diff --name-only <ref>...HEAD`. Only used by --format gha.
    /// If unset, all units are marked changed.
    #[arg(long, global = true)]
    base_ref: Option<String>,

    /// Compare evaluated stack inputs at the merge base and HEAD (requires --format gha and --base-ref)
    #[arg(long, requires = "base_ref")]
    compare_stack_values: bool,

    /// Bind literal terragrunt.values.hcl files from a freshly generated checkout
    #[arg(long, global = true)]
    generated_values: bool,

    /// Freshly generated checkout of the exact merge base (implies --generated-values)
    #[arg(long, requires = "compare_stack_values")]
    generated_base: Option<Utf8PathBuf>,

    /// For --format gha: emit only units with changed=true. Honors
    /// --cascade-dependencies for downstream cascading.
    #[arg(long, default_value_t = false, global = true)]
    gha_filter_unchanged: bool,

    /// For --format gha: maximum number of layer buckets the consuming workflow has hardcoded.
    /// terragrunt-dag exits non-zero if the DAG produces more layers than this.
    /// (A DAG with max layer index L requires L+1 buckets.)
    #[arg(long, global = true)]
    max_layers: Option<u32>,

    /// For --format gha: maximum matrix cells emitted in a single DAG layer (with
    /// the default --units-per-job 1, one cell is one unit). Wider layers are split
    /// into consecutive layers, trading parallelism for a matrix the consumer can
    /// expand. GitHub Actions caps a matrix at 256 jobs per workflow run, so a
    /// workflow with several layer jobs wants a lower value. 0 disables splitting.
    #[arg(long, global = true, default_value_t = terragrunt_dag::output::DEFAULT_MAX_UNITS_PER_LAYER)]
    max_units_per_layer: u32,

    /// For --format gha: units packed into a single matrix cell. Units in a layer are
    /// mutually independent, so one job can run several back to back; this narrows a
    /// wide layer without adding depth, unlike --max-units-per-layer. Above 1, entries
    /// carry a `units` list instead of a scalar `working-directory`.
    #[arg(long, global = true, default_value_t = 1)]
    units_per_job: u32,
}

#[derive(Subcommand)]
enum Commands {
    /// Analyze dependency cycles in detail
    Cycles,
    /// Render sanitized plan JSON or an apply journal from stdin as ordered Markdown pages
    Report(report::Options),
    /// Seal saved plan files into a manifest and print its review digest
    SealPlans {
        #[command(flatten)]
        inputs: plans::Inputs,
        /// Validity period starting at sealing, in seconds
        #[arg(long)]
        ttl_seconds: std::num::NonZeroU64,
    },
    /// Verify and consume an approved bundle once in dependency order
    ApplyPlans {
        #[command(flatten)]
        inputs: plans::Inputs,
        /// SHA-256 of the manifest from the trusted review
        #[arg(long)]
        digest: String,
        /// Existing private, durable directory shared by all consumers
        #[arg(long)]
        claims: Utf8PathBuf,
    },
}

#[derive(Clone, ValueEnum)]
enum Format {
    Json,
    Yaml,
    Atlantis,
    Digger,
    Gha,
}

impl From<Format> for OutputFormat {
    fn from(f: Format) -> Self {
        match f {
            Format::Json => OutputFormat::Json,
            Format::Yaml => OutputFormat::Yaml,
            Format::Atlantis => OutputFormat::Atlantis,
            Format::Digger => OutputFormat::Digger,
            Format::Gha => OutputFormat::Gha,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.compare_stack_values && (cli.command.is_some() || !matches!(cli.format, Format::Gha)) {
        eprintln!("Error: --compare-stack-values requires --format gha without a subcommand");
        return ExitCode::FAILURE;
    }
    let result = match &cli.command {
        None => run(cli),
        Some(Commands::Cycles) => run_cycles_command(&cli),
        Some(Commands::Report(options)) => options.run(cli.root.as_deref()),
        Some(Commands::SealPlans {
            inputs,
            ttl_seconds,
        }) => discover_and_process(&cli).and_then(|graph| inputs.seal(graph, ttl_seconds.get())),
        Some(Commands::ApplyPlans {
            inputs,
            digest,
            claims,
        }) => discover_and_process(&cli).and_then(|graph| inputs.apply(graph, digest, claims)),
    };
    if let Err(e) = result {
        eprintln!("Error: {}", e);
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

struct DiscoveredProjects {
    root: Utf8PathBuf,
    projects: Vec<Project>,
    changed_files: Option<HashSet<PathBuf>>,
    changed_units: HashSet<String>,
}

/// List the emitted projects on stderr so tools that consume stdout (Atlantis
/// pre-workflow hooks, CI matrix steps) can still see what was generated.
fn report_projects(discovered: &DiscoveredProjects) {
    let report = report_generated_projects(&discovered.projects, &discovered.root);

    eprintln!("Generated {} projects:", report.len());

    let width = report.iter().map(|r| r.dir.len()).max().unwrap_or(0);
    for entry in &report {
        if entry.dependencies.is_empty() {
            eprintln!("  {:<width$} (layer {})", entry.dir, entry.layer, width = width);
        } else {
            eprintln!(
                "  {:<width$} (layer {}) <- {}",
                entry.dir,
                entry.layer,
                entry.dependencies.join(", "),
                width = width
            );
        }
    }
}

fn discover_and_process(cli: &Cli) -> Result<DiscoveredProjects, Box<dyn std::error::Error>> {
    let for_plans = matches!(cli.command, Some(Commands::SealPlans { .. } | Commands::ApplyPlans { .. }));
    if for_plans && (cli.base_ref.is_some() || cli.gha_filter_unchanged) {
        return Err("Saved plans select units with the scan root and --filter, not GHA change detection".into());
    }
    let root = cli.root.clone().ok_or("Root directory is required")?;

    if !root.exists() {
        return Err(format!("Root directory does not exist: {}", root).into());
    }

    let root = root.canonicalize_utf8().map_err(|e| format!("Failed to canonicalize root directory: {}", e))?;

    if cli.verbose {
        eprintln!("Scanning directory: {}", root);
    }

    let discovered = discover_files(&root)?;

    if cli.verbose {
        eprintln!(
            "Found {} terragrunt projects and {} stack files",
            discovered.units.len(),
            discovered.stack_files.len()
        );
    }

    let generated = cli.generated_values || cli.generated_base.is_some();
    if cli.compare_stack_values && generated && cli.generated_base.is_none() {
        return Err("--compare-stack-values with --generated-values requires --generated-base".into());
    }
    let cache = if generated {
        ParseCache::with_generated_values(&root, cli.generated_base.clone())?
    } else {
        ParseCache::new()
    };
    let options = terragrunt_dag::resolver::ResolveOptions {
        strict: cli.strict || for_plans || generated,
        ..Default::default()
    };
    let (expanded, mut changed_files, changed_units) = if cli.compare_stack_values {
        let (expanded, changes) = stack::compare::expand_against(
            &root,
            cli.base_ref.as_deref().ok_or("missing --base-ref")?,
            discovered,
            &cache,
            options,
        )?;
        match changes {
            Some(changes) => (expanded, Some(changes.files), changes.units),
            None => (expanded, None, HashSet::new()),
        }
    } else {
        let changed = match (&cli.command, &cli.format, &cli.base_ref) {
            (None, Format::Gha, Some(base_ref)) => {
                let paths = match changes::diff_against(base_ref, root.as_std_path()) {
                    Ok(paths) => paths,
                    Err(err) if generated => return Err(err.into()),
                    Err(err) => {
                        eprintln!("Warning: git diff failed, treating all units as unchanged: {err}");
                        HashSet::new()
                    }
                };
                cache.set_changed_files(&paths);
                Some(paths)
            }
            _ => None,
        };
        let expanded = stack::expand_with_options(discovered.units, &discovered.stack_files, &cache, options);
        (expanded, changed, HashSet::new())
    };

    if cli.verbose && !expanded.synthetic_projects.is_empty() {
        eprintln!("Expanded stacks into {} synthetic units", expanded.synthetic_projects.len());
    }

    if !expanded.eval_report.is_empty() {
        let report = expanded.eval_report;
        eprintln!(
            "Warning: {} soft eval failure(s) during stack expansion (values: {}, source paths: {}, file I/O stubs: {}, recursion cycles: {}, remote sources skipped: {}, missing child stacks: {}, depth exceeded: {})",
            report.total(),
            report.values_failures,
            report.source_path_failures,
            report.file_io_failures,
            report.cycle_skipped,
            report.remote_sources_skipped,
            report.missing_child_stack,
            report.recursion_depth_exceeded,
        );
        if matches!(cli.format, Format::Gha) && report.source_path_failures > 0 {
            return Err("Cannot build a matrix with incomplete stack declarations".into());
        }
        if generated {
            return Err("Cannot use incomplete generated values or stack declarations".into());
        }
        if cli.strict || for_plans {
            return Err(format!(
                "{} soft eval failure(s) under --strict (use without --strict to continue)",
                report.total()
            )
            .into());
        }
    }

    let filtered_paths = if let Some(ref pattern) = cli.filter {
        filter_projects(expanded.unit_dirs, pattern, &root)?
    } else {
        expanded.unit_dirs
    };

    if cli.verbose {
        eprintln!("Processing {} projects (after filter)", filtered_paths.len());
    }

    let results = process_all_projects(filtered_paths, &cache, cli.cascade_dependencies);

    if cli.verbose {
        let (cache_entries, cache_deps) = cache.stats();
        eprintln!("Cache stats: {} files parsed, {} total dependencies", cache_entries, cache_deps);
    }

    let mut projects = Vec::new();
    let mut errors = Vec::new();
    let mut filtered_no_terraform = 0;

    for result in results {
        match result {
            ProjectResult::Ok(project) => {
                if project.has_terraform_source {
                    projects.push(project);
                } else {
                    filtered_no_terraform += 1;
                    if cli.verbose {
                        eprintln!("Filtered out project (no terraform block): {}", project.dir);
                    }
                }
            }
            ProjectResult::Err {
                path,
                error,
            } => {
                errors.push((path, error));
            }
        }
    }

    if cache.has_unresolved_dependencies() {
        if options.strict {
            return Err("Cannot determine dependency order under --strict or with generated values".into());
        }
        if cli.compare_stack_values {
            changed_files = None;
            eprintln!("Warning: unresolved dependency paths, treating all units as changed");
        } else {
            eprintln!("Warning: unresolved dependency paths may leave the graph incomplete");
        }
    }

    if !errors.is_empty() {
        eprintln!("Warning: {} projects failed to process:", errors.len());
        for (path, error) in &errors {
            eprintln!("  {}: {}", path, error);
        }
        if options.strict {
            return Err("Cannot use an incomplete graph under --strict".into());
        }
        if cli.compare_stack_values {
            return Err("Cannot compare stack values with an incomplete graph".into());
        }
    }

    // Append synthetic stack-generated projects (filtered by pattern if set).
    let synthetic = if let Some(ref pattern) = cli.filter {
        filter_synthetic(expanded.synthetic_projects, pattern, &root)?
    } else {
        expanded.synthetic_projects
    };
    projects.extend(synthetic);

    if cli.verbose {
        eprintln!("Successfully processed {} projects", projects.len());
        if filtered_no_terraform > 0 {
            eprintln!("Filtered out {} projects without terraform source", filtered_no_terraform);
        }
    }

    Ok(DiscoveredProjects {
        root,
        projects,
        changed_files,
        changed_units,
    })
}

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    let discovered = discover_and_process(&cli)?;
    let format: OutputFormat = cli.format.clone().into();

    if cli.verbose {
        report_projects(&discovered);
    }

    if discovered.projects.is_empty() {
        let config = build_output_config(&cli, &discovered.root, format, discovered.changed_files)?;
        let output = generate_output(&[], format, &config)?;
        println!("{}", output);
        return Ok(());
    }

    let strict = cli.strict || cli.generated_values || cli.generated_base.is_some();
    // Cycle detection
    let edges = build_edges_from_projects(&discovered.projects);
    let cycle_result = detect_cycles(&edges);

    if !cycle_result.cycles.is_empty() {
        report_cycles(&cycle_result, &mut io::stderr())?;

        if strict {
            return Err("Dependency cycles detected".into());
        }
    }

    // Dependencies that match no emitted unit are dropped during layering, so
    // the affected units land in layer 0 as if they were independent.
    let linkage = analyze_dependency_linkage(&discovered.projects);
    if !linkage.dangling.is_empty() {
        if linkage.is_fully_collapsed() {
            eprintln!(
                "Warning: all {} declared dependencies point outside the emitted units; every unit will be reported as layer 0 with no ordering guarantee",
                linkage.dangling.len()
            );
        } else if cli.verbose {
            eprintln!(
                "Warning: {} of {} declared dependencies point outside the emitted units",
                linkage.dangling.len(),
                linkage.dangling.len() + linkage.resolved
            );
        }

        if cli.verbose || linkage.is_fully_collapsed() {
            let rel = |p: &str| {
                Utf8Path::new(p).strip_prefix(&discovered.root).map(|r| r.to_string()).unwrap_or_else(|_| p.to_string())
            };
            for d in linkage.dangling.iter().take(10) {
                eprintln!("  {} -> {}", rel(&d.project_dir), rel(&d.target));
            }
            if linkage.dangling.len() > 10 {
                eprintln!("  ... and {} more", linkage.dangling.len() - 10);
            }
        }

        if strict && (cli.filter.is_none() || linkage.is_fully_collapsed()) {
            return Err("Dependency targets missing from the emitted graph".into());
        }
    }

    // Generate output
    let config = build_output_config(&cli, &discovered.root, format, discovered.changed_files)?;
    let output = if cli.compare_stack_values {
        terragrunt_dag::output::generate_gha(&discovered.projects, &config, &discovered.changed_units)?
    } else {
        generate_output(&discovered.projects, format, &config)?
    };
    println!("{}", output);

    Ok(())
}

fn format_label(format: OutputFormat) -> &'static str {
    match format {
        OutputFormat::Json => "json",
        OutputFormat::Yaml => "yaml",
        OutputFormat::Atlantis => "atlantis",
        OutputFormat::Digger => "digger",
        OutputFormat::Gha => "gha",
    }
}

fn build_output_config(
    cli: &Cli,
    root: &Utf8PathBuf,
    format: OutputFormat,
    changed_files: Option<HashSet<PathBuf>>,
) -> Result<OutputConfig, Box<dyn std::error::Error>> {
    if format != OutputFormat::Gha {
        let format_name = format_label(format);
        if cli.base_ref.is_some() {
            eprintln!("Warning: --base-ref is ignored for --format {} (only used by --format gha)", format_name);
        }
        if cli.gha_filter_unchanged {
            eprintln!(
                "Warning: --gha-filter-unchanged is ignored for --format {} (only used by --format gha)",
                format_name
            );
        }
        if cli.max_layers.is_some() {
            eprintln!("Warning: --max-layers is ignored for --format {} (only used by --format gha)", format_name);
        }
        if cli.max_units_per_layer != terragrunt_dag::output::DEFAULT_MAX_UNITS_PER_LAYER {
            eprintln!(
                "Warning: --max-units-per-layer is ignored for --format {} (only used by --format gha)",
                format_name
            );
        }
        if cli.units_per_job != 1 {
            eprintln!("Warning: --units-per-job is ignored for --format {} (only used by --format gha)", format_name);
        }
    }

    Ok(OutputConfig {
        base_dir: cli
            .base_dir
            .as_ref()
            .map(|p| p.canonicalize_utf8().map_err(|e| format!("Failed to canonicalize base directory '{}': {}", p, e)))
            .transpose()?
            .or_else(|| Some(root.clone())),
        terraform_version: cli.terraform_version.clone(),
        workflow: Some(cli.workflow.clone()),
        workspace: cli.workspace.clone(),
        include_self_in_watch: true,
        autoplan_enabled: cli.autoplan,
        automerge: cli.automerge,
        parallel_apply: cli.parallel_apply,
        changed_files,
        gha_filter_unchanged: cli.gha_filter_unchanged,
        cascade_unchanged: cli.cascade_dependencies,
        gha_max_layers: cli.max_layers,
        gha_max_units_per_layer: cli.max_units_per_layer,
        gha_units_per_job: cli.units_per_job,
    })
}

/// Filter project paths by glob pattern
fn filter_projects(
    paths: Vec<Utf8PathBuf>,
    pattern: &str,
    base_dir: &Utf8PathBuf,
) -> Result<Vec<Utf8PathBuf>, Box<dyn std::error::Error>> {
    use glob::Pattern;

    let glob_pattern = Pattern::new(pattern)?;

    Ok(paths
        .into_iter()
        .filter(|path| {
            // Try to match against relative path from base_dir
            if let Ok(relative) = path.strip_prefix(base_dir) {
                glob_pattern.matches(relative.as_str())
            } else {
                glob_pattern.matches(path.as_str())
            }
        })
        .collect())
}

/// Filter synthetic projects by glob pattern
fn filter_synthetic(
    projects: Vec<Project>,
    pattern: &str,
    base_dir: &Utf8PathBuf,
) -> Result<Vec<Project>, Box<dyn std::error::Error>> {
    use glob::Pattern;

    let glob_pattern = Pattern::new(pattern)?;

    Ok(projects
        .into_iter()
        .filter(|p| {
            if let Ok(relative) = p.dir.strip_prefix(base_dir) {
                glob_pattern.matches(relative.as_str())
            } else {
                glob_pattern.matches(p.dir.as_str())
            }
        })
        .collect())
}

/// Build dependency edges from projects
///
/// Currently only tracks "Dependency" type edges (from project_dependencies).
/// Future: Include, ReadConfig, etc. from watch files.
fn build_edges_from_projects(projects: &[Project]) -> Vec<DependencyEdge> {
    projects
        .iter()
        .flat_map(|p| {
            p.project_dependencies.iter().map(move |dep| DependencyEdge {
                from: p.dir.to_string(),
                to: dep.clone(),
                edge_type: EdgeType::Dependency,
            })
        })
        .collect()
}

/// Run the cycles subcommand
fn run_cycles_command(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    let discovered = discover_and_process(cli)?;

    let edges = build_edges_from_projects(&discovered.projects);
    let cycle_result = detect_cycles(&edges);

    analyze_cycles(&cycle_result, &edges, &mut io::stderr())?;

    if !cycle_result.cycles.is_empty() {
        return Err("Dependency cycles detected".into());
    }

    Ok(())
}
