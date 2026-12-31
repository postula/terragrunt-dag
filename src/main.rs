//! terragrunt-dag CLI - Generate dependency graph for terragrunt projects

mod inputs;
mod planner;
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
    format: OutputFormat,

    /// Verbose output (debug info to stderr)
    #[arg(short, long, global = true)]
    verbose: bool,

    /// Filter projects by glob pattern (e.g., 'prod/*', '**/vpc'). Repeat to select more
    #[arg(long, global = true, value_name = "PATTERN")]
    filter: Vec<String>,

    /// Drop projects by glob pattern after checking the complete graph. Repeatable.
    /// With --format gha, dependents of an excluded change are still selected
    #[arg(long, global = true, value_name = "PATTERN")]
    exclude: Vec<String>,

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

    /// For --format gha: ignore layers and pack units across the whole selection.
    /// Plans only read state, so they need no ordering. Do not use it to apply
    #[arg(long, global = true)]
    flat: bool,

    /// For --flat: grow cells beyond --units-per-job until at most N remain.
    /// Entries always carry a `units` list
    #[arg(long, global = true, value_name = "N", requires = "flat", value_parser = clap::value_parser!(u32).range(1..))]
    max_jobs: Option<u32>,

    /// For --format gha: add `skip` to every entry and emit a single `"skip":true`
    /// placeholder when no unit is selected
    #[arg(long, global = true)]
    gha_empty_entry: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Analyze dependency cycles in detail
    Cycles,
    /// Plan the units of one matrix cell and print sanitized rows for `report`
    Plan(planner::Options),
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
    /// Check an approved bundle and print its manifest without claiming or running it
    VerifyPlans {
        #[command(flatten)]
        inputs: plans::Inputs,
        /// SHA-256 of the manifest from the trusted review
        #[arg(long)]
        digest: String,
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

impl Cli {
    fn generated(&self) -> bool {
        self.generated_values || self.generated_base.is_some()
    }

    fn saved_plans(&self) -> bool {
        matches!(
            self.command,
            Some(Commands::SealPlans { .. } | Commands::VerifyPlans { .. } | Commands::ApplyPlans { .. })
        )
    }

    fn strict_graph(&self) -> bool {
        self.strict || self.generated() || self.saved_plans()
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.compare_stack_values && (cli.command.is_some() || cli.format != OutputFormat::Gha) {
        eprintln!("Error: --compare-stack-values requires --format gha without a subcommand");
        return ExitCode::FAILURE;
    }
    let result = match &cli.command {
        None => run(cli),
        Some(Commands::Cycles) => run_cycles_command(&cli),
        Some(Commands::Plan(_)) if cli.base_dir.is_some() || !cli.filter.is_empty() || !cli.exclude.is_empty() => {
            Err("plan runs the units of --cell as given, so --filter and --exclude belong to discovery and --base-dir is unsupported".into())
        }
        Some(Commands::Plan(options)) => options.run(cli.root.as_deref()),
        Some(Commands::Report(options)) => options.run(cli.root.as_deref()),
        Some(Commands::SealPlans {
            inputs,
            ttl_seconds,
        }) => discover_and_process(&cli).and_then(|graph| inputs.seal(graph, ttl_seconds.get())),
        Some(Commands::VerifyPlans {
            inputs,
            digest,
        }) => discover_and_process(&cli).and_then(|graph| inputs.print_verified(graph, digest)),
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
    /// Units left out by `--filter`, whose absence from the graph is intentional.
    excluded_dirs: HashSet<String>,
    /// Units matching `--exclude`, dropped once the graph is validated.
    dropped_dirs: HashSet<String>,
}

fn patterns(globs: &[String]) -> Result<Vec<glob::Pattern>, glob::PatternError> {
    globs.iter().map(|glob| glob::Pattern::new(glob)).collect()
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
    if cli.saved_plans() && (cli.base_ref.is_some() || cli.gha_filter_unchanged) {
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

    let generated = cli.generated();
    if cli.compare_stack_values && generated && cli.generated_base.is_none() {
        return Err("--compare-stack-values with --generated-values requires --generated-base".into());
    }
    let cache = if generated {
        ParseCache::with_generated_values(&root, cli.generated_base.clone())?
    } else {
        ParseCache::new()
    };
    let options = terragrunt_dag::resolver::ResolveOptions {
        strict: cli.strict_graph(),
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
            (None, OutputFormat::Gha, Some(base_ref)) => {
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
        if cli.format == OutputFormat::Gha && report.source_path_failures > 0 {
            return Err("Cannot build a matrix with incomplete stack declarations".into());
        }
        if generated {
            return Err("Cannot use incomplete generated values or stack declarations".into());
        }
        if options.strict {
            return Err(format!(
                "{} soft eval failure(s) under --strict (use without --strict to continue)",
                report.total()
            )
            .into());
        }
    }

    let mut excluded_dirs = HashSet::new();
    let filters = patterns(&cli.filter)?;
    let excludes = patterns(&cli.exclude)?;
    let matches = |patterns: &[glob::Pattern], dir: &Utf8Path| {
        patterns.iter().any(|pattern| pattern.matches(dir.strip_prefix(&root).unwrap_or(dir).as_str()))
    };
    let mut included = |dir: &Utf8Path| {
        if !filters.is_empty() && !matches(&filters, dir) {
            excluded_dirs.insert(dir.to_string());
            return false;
        }
        true
    };
    let filtered_paths: Vec<_> = expanded.unit_dirs.into_iter().filter(|dir| included(dir)).collect();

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

    projects.extend(expanded.synthetic_projects.into_iter().filter(|p| included(&p.dir)));

    let (dropped, mut kept): (Vec<_>, Vec<_>) = projects.into_iter().partition(|p| matches(&excludes, &p.dir));
    let dropped_dirs = dropped.iter().map(|p| p.dir.to_string()).collect();
    // Saved plans must see an excluded prerequisite as missing. Everything else
    // validates the graph first.
    if !cli.saved_plans() {
        kept.extend(dropped);
    }
    let projects = kept;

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
        excluded_dirs,
        dropped_dirs,
    })
}

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    let mut discovered = discover_and_process(&cli)?;

    if cli.verbose {
        report_projects(&discovered);
    }

    let strict = cli.strict_graph();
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
    let mut linkage = analyze_dependency_linkage(&discovered.projects);
    // A filter can intentionally omit every prerequisite of an emitted unit.
    // Saved plans still validate the complete selected graph separately.
    linkage.dangling.retain(|d| !discovered.excluded_dirs.contains(&d.target));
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

        if strict {
            return Err("Dependency targets missing from the emitted graph".into());
        }
    }

    // Generate output
    let mut config = build_output_config(&cli, &discovered.root, discovered.changed_files)?;
    if cli.format == OutputFormat::Gha {
        config.gha_excluded_dirs = discovered.dropped_dirs;
    } else {
        discovered.projects.retain(|p| !discovered.dropped_dirs.contains(p.dir.as_str()));
    }
    let output = if cli.compare_stack_values {
        terragrunt_dag::output::generate_gha(&discovered.projects, &config, &discovered.changed_units)?
    } else {
        generate_output(&discovered.projects, cli.format, &config)?
    };
    println!("{}", output);

    Ok(())
}

fn build_output_config(
    cli: &Cli,
    root: &Utf8PathBuf,
    changed_files: Option<HashSet<PathBuf>>,
) -> Result<OutputConfig, Box<dyn std::error::Error>> {
    if cli.format != OutputFormat::Gha
        && let Some(format) = cli.format.to_possible_value()
    {
        for (flag, used) in [
            ("base-ref", cli.base_ref.is_some()),
            ("gha-filter-unchanged", cli.gha_filter_unchanged),
            ("max-layers", cli.max_layers.is_some()),
            ("max-units-per-layer", cli.max_units_per_layer != terragrunt_dag::output::DEFAULT_MAX_UNITS_PER_LAYER),
            ("units-per-job", cli.units_per_job != 1),
            ("flat", cli.flat),
            ("gha-empty-entry", cli.gha_empty_entry),
        ] {
            if used {
                eprintln!(
                    "Warning: --{flag} is ignored for --format {} (only used by --format gha)",
                    format.get_name()
                );
            }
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
        gha_excluded_dirs: HashSet::new(),
        gha_flat: cli.flat,
        gha_max_jobs: cli.max_jobs,
        gha_empty_entry: cli.gha_empty_entry,
    })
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
