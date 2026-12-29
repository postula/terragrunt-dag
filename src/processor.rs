//! Parallel processing of terragrunt projects.
//!
//! This module provides simple, testable parallel processing of discovered
//! terragrunt projects using rayon.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use camino::{Utf8Path, Utf8PathBuf};
use rayon::prelude::*;
use thiserror::Error;

use crate::parser::ExtractedDep;
use crate::project::Project;

/// Errors that can occur during project processing
#[derive(Error, Debug)]
pub enum ProcessError {
    #[error("Failed to parse config: {0}")]
    ParseError(#[from] crate::parser::ParseError),
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
    #[error("Circular reference detected: {0}")]
    CircularReference(String),
}

/// Result of processing a single project
#[derive(Debug)]
pub enum ProjectResult {
    /// Successfully processed project
    Ok(Project),
    /// Failed to process - path and error message
    Err {
        path: Utf8PathBuf,
        error: String,
    },
}

/// Cached config data
struct CachedConfig {
    deps: Vec<ExtractedDep>,
    local_paths: Vec<crate::local_paths::Reference>,
    bindings: hcl::Body,
    has_terraform_block: bool,
}

/// Bound values for a synthetic stack unit.
///
/// Built lazily during stack expansion and consumed by the resolver when
/// evaluating `values.X.Y` references inside the unit's templated config.
#[derive(Debug, Clone)]
pub struct StackBinding {
    /// Fully evaluated `values = { ... }` object for this unit.
    pub values: hcl::Value,
    /// Source `terragrunt.stack.hcl` that produced this binding.
    pub stack_file: Utf8PathBuf,
    /// `unit.path` from the parent stack file.
    pub parent_unit_path: String,
}

/// Cache for parsed terragrunt configs.
///
/// Thread-safe for parallel processing with rayon.
/// Caches parsed configs to avoid re-parsing the same file.
pub struct ParseCache {
    pub(crate) generated: Option<crate::stack::generated::Generated>,
    unresolved_dependencies: AtomicBool,
    pub(crate) paths: crate::local_paths::PathCache,
    /// Map from canonicalized file path to parsed config
    cache: RwLock<HashMap<Utf8PathBuf, Arc<CachedConfig>>>,
    /// Bound values keyed by absolute expanded-unit directory.
    pub stack_bindings: RwLock<HashMap<Utf8PathBuf, StackBinding>>,
    /// Parsed `terragrunt.stack.hcl` files keyed by canonical path. Avoids
    /// re-parsing when both discovery and recursive expansion visit the same
    /// stack file.
    pub stack_parses: RwLock<HashMap<Utf8PathBuf, crate::stack::ParsedStack>>,
}

impl ParseCache {
    /// Create a new empty parse cache
    pub fn new() -> Self {
        Self {
            generated: None,
            unresolved_dependencies: AtomicBool::new(false),
            cache: RwLock::new(HashMap::new()),
            paths: Default::default(),
            stack_bindings: RwLock::new(HashMap::new()),
            stack_parses: RwLock::new(HashMap::new()),
        }
    }

    /// Bind generated values to the scan checkout and optional merge-base checkout.
    /// Fails if the scan directory is outside a repository.
    pub fn with_generated_values(root: &Utf8Path, base: Option<Utf8PathBuf>) -> std::io::Result<Self> {
        let root = crate::resolver::find_repo_root(root)
            .ok_or_else(|| std::io::Error::other("generated values require a repository root"))?;
        Ok(Self {
            generated: Some(crate::stack::generated::Generated {
                root,
                base,
            }),
            ..Self::new()
        })
    }

    /// Whether a direct dependency expression failed to resolve during this scan.
    pub fn has_unresolved_dependencies(&self) -> bool {
        self.unresolved_dependencies.load(Ordering::Relaxed)
    }

    /// Retain changed paths so deleted files and directories still match their consumers.
    pub fn set_changed_files(&self, files: &std::collections::HashSet<std::path::PathBuf>) {
        self.paths.set_changed_files(files);
    }

    /// Get or parse a config file, returning the full config.
    ///
    /// Returns cached result if available, otherwise parses and caches.
    fn get_or_parse_config(&self, path: &Utf8Path) -> Result<Arc<CachedConfig>, ProcessError> {
        // Normalize path for cache key
        let key = path.canonicalize_utf8().unwrap_or_else(|_| path.to_path_buf());

        // Check cache first; drop the read guard before parsing to avoid
        // blocking other readers while we do filesystem work.
        if let Some(config) = self.cache.read().expect("parse cache poisoned").get(&key) {
            return Ok(config.clone());
        }

        // Parse and cache
        let (parsed, local_paths, bindings) = crate::parser::parse_with_references(path)?;
        let cached = Arc::new(CachedConfig {
            local_paths,
            bindings,
            deps: parsed.deps,
            has_terraform_block: parsed.has_terraform_block,
        });
        self.cache.write().expect("parse cache poisoned").insert(key, cached.clone());
        Ok(cached)
    }

    /// Get or parse a config file, returning just the deps (for backwards compatibility).
    ///
    /// Returns cached result if available, otherwise parses and caches.
    pub fn get_or_parse(&self, path: &Utf8Path) -> Result<Vec<ExtractedDep>, ProcessError> {
        let config = self.get_or_parse_config(path)?;
        Ok(config.deps.clone())
    }

    /// Get cache statistics (for debugging/logging)
    ///
    /// Returns (entries, total_deps)
    pub fn stats(&self) -> (usize, usize) {
        let guard = self.cache.read().expect("parse cache poisoned");
        let entries = guard.len();
        let total_deps: usize = guard.values().map(|c| c.deps.len()).sum();
        (entries, total_deps)
    }
}

impl Default for ParseCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Process discovered project paths in parallel.
///
/// Takes a list of project directories (containing terragrunt.hcl) and
/// processes each one in parallel, returning results for all.
pub fn process_projects(paths: Vec<Utf8PathBuf>) -> Vec<ProjectResult> {
    paths.into_par_iter().map(process_single_project).collect()
}

/// Process all discovered projects in parallel using shared cache.
///
/// Uses a shared ParseCache to avoid re-parsing the same config files
/// when they are referenced by multiple projects.
///
/// If cascade=true, includes transitive dependencies (dependencies of dependencies).
pub fn process_all_projects(project_dirs: Vec<Utf8PathBuf>, cache: &ParseCache, cascade: bool) -> Vec<ProjectResult> {
    project_dirs
        .into_par_iter()
        .map(|dir| match process_project_with_deps(&dir, cache, cascade) {
            Ok(project) => ProjectResult::Ok(project),
            Err(e) => ProjectResult::Err {
                path: dir,
                error: e.to_string(),
            },
        })
        .collect()
}

/// Process a single project directory.
///
/// This is the integration point where parsing, resolution, and project
/// building will happen. For now, creates a placeholder project.
fn process_single_project(path: Utf8PathBuf) -> ProjectResult {
    // Derive project name from path
    let name = derive_project_name(&path);

    ProjectResult::Ok(Project {
        name,
        dir: path,
        project_dependencies: vec![],
        watch_files: vec![],
        has_terraform_source: false,
    })
}

/// Derive a project name from its path.
///
/// Convention: use path components joined with underscores.
/// Skips common prefixes like "live", "terragrunt", "infrastructure", "repo".
///
/// Examples:
/// - "/repo/live/prod/vpc" -> "prod_vpc"
/// - "/terragrunt/staging/app" -> "staging_app"
fn derive_project_name(path: &Utf8PathBuf) -> String {
    let components: Vec<&str> = path
        .components()
        .filter_map(|c| match c {
            camino::Utf8Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();

    // Skip common root directories and repository names
    let skip_prefixes = ["live", "terragrunt", "infrastructure", "infra", "repo", "projects"];

    // Filter out skip prefixes from all components
    let meaningful: Vec<&str> = components.iter().filter(|c| !skip_prefixes.contains(c)).copied().collect();

    if meaningful.is_empty() {
        "unknown".to_string()
    } else {
        meaningful.join("_")
    }
}

/// Process a single project with recursive config loading.
///
/// This function:
/// 1. Parses the project's terragrunt.hcl (using cache)
/// 2. Recursively loads read_terragrunt_config and include targets
/// 3. Resolves all paths with correct context (relative to their source file)
/// 4. Merges dependencies and watch files
/// 5. Deduplicates the final result
/// 6. If cascade=true, includes transitive dependencies (dependencies of dependencies)
///
/// Uses the provided cache for parsed configs to avoid re-parsing.
pub fn process_project_with_deps(
    project_dir: &Utf8Path,
    cache: &ParseCache,
    cascade: bool,
) -> Result<Project, ProcessError> {
    process_project_with_deps_inner(project_dir, cache, cascade, None, None)
}

/// Variant of [`process_project_with_deps`] that injects bound `values` from a
/// parent `terragrunt.stack.hcl` unit so the resolver can substitute
/// `values.X.Y` references.
pub fn process_project_with_deps_with_values(
    project_dir: &Utf8Path,
    cache: &ParseCache,
    cascade: bool,
    values: hcl::Value,
) -> Result<Project, ProcessError> {
    process_project_with_deps_inner(project_dir, cache, cascade, Some(values), None)
}

/// Maps a shared module's on-disk location to the `.terragrunt-stack/` path a
/// stack unit materializes at.
///
/// Terragrunt copies the module tree into the unit directory, so a relative
/// `config_path` resolves from the generated location, not from the module
/// source. Config files are still read from `source_module`, which is the only
/// place they exist when the stack has not been generated.
pub struct UnitAnchor {
    pub source_module: Utf8PathBuf,
    pub unit_dir: Utf8PathBuf,
}

impl UnitAnchor {
    /// Rebase `dir` from the module tree onto the materialized unit tree.
    fn remap(&self, dir: &Utf8Path) -> Utf8PathBuf {
        match dir.strip_prefix(&self.source_module) {
            Ok(rest) => self.unit_dir.join(rest),
            Err(_) => dir.to_path_buf(),
        }
    }
}

/// Variant of [`process_project_with_deps_with_values`] for a stack unit whose
/// `.terragrunt-stack/` directory has not been generated on disk.
///
/// Reads config from `anchor.source_module` but resolves dependency paths as
/// if it lived at `anchor.unit_dir`, so siblings link to each other instead of
/// to the shared module sources.
pub fn process_synthetic_unit(
    anchor: &UnitAnchor,
    cache: &ParseCache,
    cascade: bool,
    values: Option<hcl::Value>,
) -> Result<Project, ProcessError> {
    process_project_with_deps_inner(&anchor.source_module, cache, cascade, values, Some(anchor))
}

fn process_project_with_deps_inner(
    project_dir: &Utf8Path,
    cache: &ParseCache,
    cascade: bool,
    values: Option<hcl::Value>,
    anchor: Option<&UnitAnchor>,
) -> Result<Project, ProcessError> {
    let mut ctx = LoadContext::new(project_dir, cache);
    ctx.values = values.as_ref();
    ctx.anchor = anchor;
    load_config_recursive(&project_dir.join("terragrunt.hcl"), &mut ctx)?;

    // Walk the dependency graph once, after all includes have contributed their edges.
    if cascade {
        expand_dependencies(&mut ctx.project_dependencies, cache)?;
    }
    ctx.project_dependencies.sort();
    ctx.project_dependencies.dedup();
    ctx.watch_files.sort();
    ctx.watch_files.dedup();

    let dir = anchor.map_or(project_dir, |a| &a.unit_dir).to_owned();
    Ok(Project {
        name: derive_project_name(&dir),
        dir,
        project_dependencies: ctx.project_dependencies,
        watch_files: ctx.watch_files,
        has_terraform_source: ctx.has_terraform_source,
    })
}

struct LoadContext<'a> {
    project_dir: &'a Utf8Path,
    cache: &'a ParseCache,
    visited: HashSet<Utf8PathBuf>,
    project_dependencies: Vec<String>,
    watch_files: Vec<Utf8PathBuf>,
    has_terraform_source: bool,
    transitive: bool,
    values: Option<&'a hcl::Value>,
    anchor: Option<&'a UnitAnchor>,
}

impl<'a> LoadContext<'a> {
    fn new(project_dir: &'a Utf8Path, cache: &'a ParseCache) -> Self {
        Self {
            project_dir,
            cache,
            visited: HashSet::new(),
            project_dependencies: Vec::new(),
            watch_files: Vec::new(),
            has_terraform_source: false,
            transitive: false,
            values: None,
            anchor: None,
        }
    }

    fn resolver(&self, config_dir: Utf8PathBuf, project_dir: Utf8PathBuf) -> crate::resolver::ResolveContext {
        let mut ctx = crate::resolver::ResolveContext::for_included_config(config_dir, project_dir);
        ctx.values = self.values.cloned();
        ctx.generated = self.cache.generated.is_some();
        ctx.options.strict = true;
        ctx
    }
}

fn expand_dependencies(dependencies: &mut Vec<String>, cache: &ParseCache) -> Result<(), ProcessError> {
    let mut visited = HashSet::new();
    let mut next = 0;
    while let Some(dep) = dependencies.get(next) {
        next += 1;
        let path = Utf8Path::new(dep);
        let file = if dep.ends_with(".hcl") {
            path.to_owned()
        } else {
            path.join("terragrunt.hcl")
        };
        if !file.exists() || !visited.insert(file.canonicalize_utf8().unwrap_or_else(|_| file.clone())) {
            continue;
        }

        // A transitive project has its own bindings and watches. Only its edges propagate.
        let mut ctx = LoadContext::new(file.parent().unwrap_or(path), cache);
        ctx.transitive = true;
        load_config_recursive(&file, &mut ctx)?;
        dependencies.extend(ctx.project_dependencies);
    }
    Ok(())
}

fn unit_inputs(
    ctx: &crate::resolver::ResolveContext,
    deps: &[ExtractedDep],
    cache: &ParseCache,
) -> crate::hcl_eval::UnitInputs {
    let mut configs = HashMap::new();
    if let Some(root) = ctx.repo_root() {
        let checkout = crate::stack::generated::Generated {
            root: root.clone(),
            base: None,
        };
        for dep in deps.iter().filter(|d| d.kind == crate::parser::DependencyKind::ReadConfig) {
            let Some(path) = ctx.resolve(&dep.path) else {
                continue;
            };
            if path.extension() != Some("hcl") || checkout.check(&path).is_err() || !path.is_file() {
                continue;
            }
            let Ok(config) = cache.get_or_parse_config(&path) else {
                continue;
            };
            // Only reuse literal locals. Never run commands or evaluate the referenced config.
            let locals = config
                .bindings
                .blocks()
                .filter(|b| b.identifier() == "locals")
                .flat_map(|b| b.body().attributes())
                .filter_map(|a| Some((a.key().to_owned(), crate::stack::generated::literal(a.expr())?)))
                .collect();
            configs.insert(
                path,
                hcl::Value::Object([("locals".to_owned(), hcl::Value::Object(locals))].into_iter().collect()),
            );
        }
    }
    crate::hcl_eval::UnitInputs {
        dir: ctx.project_dir.clone(),
        configs,
    }
}

fn load_config_recursive(config_path: &Utf8Path, ctx: &mut LoadContext) -> Result<(), ProcessError> {
    use crate::parser::DependencyKind;

    if let Some(generated) = &ctx.cache.generated {
        generated.check(config_path)?;
        if config_path.exists() && !config_path.is_file() {
            return Err(std::io::Error::other("expected a regular configuration file").into());
        }
    }

    let normalized = config_path.canonicalize_utf8().unwrap_or_else(|_| config_path.to_owned());
    if !ctx.visited.insert(normalized) || !config_path.exists() {
        return Ok(());
    }

    let config = ctx.cache.get_or_parse_config(config_path)?;
    ctx.has_terraform_source |= config.has_terraform_block;
    let deps = &config.deps;

    // Includes live in the source tree. Dependency targets are relative to the
    // materialized unit, even before Terragrunt has copied the source there.
    let config_dir = config_path.parent().unwrap_or(ctx.project_dir);
    let mut resolve_ctx = ctx.resolver(config_dir.to_owned(), ctx.project_dir.to_owned());
    let mut dep_resolve_ctx = ctx.anchor.map(|a| ctx.resolver(a.remap(config_dir), a.remap(ctx.project_dir)));
    if deps.iter().any(|d| d.kind == DependencyKind::Project) {
        let dep_resolve_ctx = dep_resolve_ctx.as_mut().unwrap_or(&mut resolve_ctx);
        dep_resolve_ctx.unit = Some(std::rc::Rc::new(unit_inputs(dep_resolve_ctx, deps, ctx.cache)));
        if config.bindings.blocks().any(|b| b.identifier() == "locals") {
            let empty = hcl::Value::Object(hcl::Map::new());
            dep_resolve_ctx.locals =
                crate::hcl_eval::evaluate_locals(&config.bindings, ctx.values.unwrap_or(&empty), dep_resolve_ctx).ok();
        }
    }
    if let Some(dep_ctx) = &dep_resolve_ctx {
        resolve_ctx.locals = dep_ctx.locals.clone();
    }
    let dep_resolve_ctx = dep_resolve_ctx.as_ref().unwrap_or(&resolve_ctx);

    if !ctx.transitive {
        ctx.cache.paths.config_watches(&config.local_paths, &resolve_ctx, &mut ctx.watch_files);
    }

    let disabled = crate::hcl_eval::disabled_dependencies(&config.bindings, dep_resolve_ctx);
    for dep in deps {
        match dep.kind {
            DependencyKind::Include | DependencyKind::ReadConfig => {
                if let Some(resolved) = resolve_ctx.resolve(&dep.path) {
                    load_config_recursive(&resolved, ctx)?;
                    ctx.watch_files.push(resolved);
                }
            }
            DependencyKind::Project => {
                if dep.enabled == Some(false) || dep.name.as_deref().is_some_and(|name| disabled.contains(name)) {
                    continue;
                }
                let Some(paths) = dep_resolve_ctx.dependency_paths(&dep.path) else {
                    // Transitive scans do not carry the target's stack bindings.
                    // Its own scan will check the expression with those values.
                    if !ctx.transitive {
                        ctx.cache.unresolved_dependencies.store(true, Ordering::Relaxed);
                    }
                    continue;
                };
                for resolved in paths {
                    // Empty fallback paths resolve to the config directory.
                    if resolved.as_str().is_empty()
                        || resolved == dep_resolve_ctx.config_dir
                        || resolved == ctx.project_dir
                        || resolved == dep_resolve_ctx.project_dir
                    {
                        continue;
                    }

                    if let Some(generated) = &ctx.cache.generated {
                        generated.check(&resolved)?;
                    }
                    ctx.project_dependencies.push(resolved.to_string());

                    ctx.watch_files.push(resolved.join("**/*.hcl"));
                    ctx.watch_files.push(resolved.join("**/*.tf*"));
                }
            }
            DependencyKind::TerraformSource => {
                if let Some(resolved) = resolve_ctx.resolve(&dep.path) {
                    if let Some(generated) = &ctx.cache.generated {
                        generated.check(&resolved)?;
                    }
                    if !ctx.transitive
                        && let Some(root) = resolve_ctx.repo_root()
                    {
                        ctx.cache.paths.module_watches(&resolved, root, &config.local_paths, &mut ctx.watch_files);
                    }
                    ctx.watch_files.push(resolved);
                }
            }
            DependencyKind::FileRead => {
                if let Some(resolved) = resolve_ctx.resolve(&dep.path) {
                    ctx.watch_files.push(resolved);
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[test]
    fn test_process_empty_list() {
        let result = process_projects(vec![]);
        assert!(result.is_empty());
    }

    #[test]
    fn test_process_single_project() {
        let paths = vec![Utf8PathBuf::from("/repo/live/prod/vpc")];
        let results = process_projects(paths);

        assert_eq!(results.len(), 1);
        match &results[0] {
            ProjectResult::Ok(project) => {
                assert_eq!(project.dir, Utf8PathBuf::from("/repo/live/prod/vpc"));
                // Name should skip "live" and "repo" prefixes
                assert_eq!(project.name, "prod_vpc");
            }
            ProjectResult::Err {
                ..
            } => panic!("Expected Ok result"),
        }
    }

    #[test]
    fn test_process_multiple_projects_parallel() {
        let paths: Vec<Utf8PathBuf> = (0..100).map(|i| Utf8PathBuf::from(format!("/repo/live/env{}/app", i))).collect();

        let results = process_projects(paths);

        assert_eq!(results.len(), 100);
        // All should succeed (placeholder implementation)
        assert!(results.iter().all(|r| matches!(r, ProjectResult::Ok(_))));
    }

    #[rstest]
    #[case("/repo/live/prod/vpc", "prod_vpc")]
    #[case("/repo/terragrunt/staging/app", "staging_app")]
    #[case("/repo/prod/vpc", "prod_vpc")]
    #[case("/repo/vpc", "vpc")]
    #[case("/projects/infra/staging/database", "staging_database")]
    #[case("/infrastructure/prod/network", "prod_network")]
    #[case("/some/path/without/skip/prefix", "some_path_without_skip_prefix")]
    fn test_derive_project_name(#[case] input_path: &str, #[case] expected_name: &str) {
        assert_eq!(derive_project_name(&Utf8PathBuf::from(input_path)), expected_name);
    }

    // ============== Recursive config loading tests ==============

    fn processor_fixture_path(name: &str) -> Utf8PathBuf {
        let manifest_dir = env!("CARGO_MANIFEST_DIR");
        Utf8PathBuf::from(manifest_dir).join("tests/fixtures/processor").join(name)
    }

    #[test]
    fn test_process_with_read_terragrunt_config() {
        let project_dir = processor_fixture_path("with_read_terragrunt_config/app");
        let cache = ParseCache::new();

        let project = process_project_with_deps(&project_dir, &cache, false).expect("should process successfully");

        // Should have dependencies from both app/terragrunt.hcl AND common.hcl
        // app has: dependency "rds"
        // common.hcl has: dependency "shared_vpc"
        // Dependencies are now absolute paths
        assert_eq!(project.project_dependencies.len(), 2);
        assert!(
            project.project_dependencies.iter().any(|d| d.ends_with("rds")),
            "Should have rds dependency. Got: {:?}",
            project.project_dependencies
        );
        assert!(
            project.project_dependencies.iter().any(|d| d.ends_with("vpc")),
            "Should have vpc dependency. Got: {:?}",
            project.project_dependencies
        );

        // Watch files should include:
        // - common.hcl (the read_terragrunt_config target)
        // - data/common.yaml (file() in common.hcl)
        assert!(project.watch_files.iter().any(|f| f.ends_with("common.hcl")));
        assert!(project.watch_files.iter().any(|f| f.ends_with("common.yaml")));
    }

    #[test]
    fn test_process_with_include_loads_deps() {
        let project_dir = processor_fixture_path("with_include_deps/live/prod/app");
        let cache = ParseCache::new();

        let project = process_project_with_deps(&project_dir, &cache, false).expect("should process successfully");

        // Should have dependency from app/terragrunt.hcl
        assert!(project.project_dependencies.iter().any(|d| d.contains("vpc")));

        // Watch files should include:
        // - root.hcl (the include target)
        // - config.yaml (file() in root.hcl)
        assert!(project.watch_files.iter().any(|f| f.ends_with("root.hcl")));
        assert!(project.watch_files.iter().any(|f| f.ends_with("config.yaml")));
    }

    #[test]
    fn test_process_with_nested_read_config() {
        let project_dir = processor_fixture_path("with_nested_read_config/app");
        let cache = ParseCache::new();

        let project = process_project_with_deps(&project_dir, &cache, false).expect("should process successfully");

        // app → env.hcl → base.hcl
        // Should collect watch files from all levels
        assert!(project.watch_files.iter().any(|f| f.ends_with("env.hcl")));
        assert!(project.watch_files.iter().any(|f| f.ends_with("base.hcl")));
        assert!(project.watch_files.iter().any(|f| f.ends_with("env.yaml")));
        assert!(project.watch_files.iter().any(|f| f.ends_with("base.yaml")));
    }

    #[test]
    fn test_process_with_circular_reference_does_not_loop() {
        let project_dir = processor_fixture_path("with_circular_reference/app");
        let cache = ParseCache::new();

        // Should complete without infinite loop
        // Circular references should be detected and skipped
        let result = process_project_with_deps(&project_dir, &cache, false);

        // Should succeed (not hang or stack overflow)
        assert!(result.is_ok());
    }

    #[test]
    fn test_process_deduplicates_watch_files() {
        // If the same file is referenced multiple times, it should appear once
        let project_dir = processor_fixture_path("with_read_terragrunt_config/app");
        let cache = ParseCache::new();

        let project = process_project_with_deps(&project_dir, &cache, false).expect("should process successfully");

        // Check no duplicates in watch_files
        let mut seen = std::collections::HashSet::new();
        for file in &project.watch_files {
            assert!(seen.insert(file.clone()), "Duplicate watch file: {}", file);
        }
    }

    // ============== ParseCache tests ==============

    #[test]
    fn test_cache_reuses_parsed_config() {
        let cache = ParseCache::new();
        let project_dir = processor_fixture_path("with_read_terragrunt_config/app");

        // Process twice
        let project1 = process_project_with_deps(&project_dir, &cache, false).expect("first processing failed");
        let project2 = process_project_with_deps(&project_dir, &cache, false).expect("second processing failed");

        // Both should have same results
        assert_eq!(project1.project_dependencies, project2.project_dependencies);
        assert_eq!(project1.watch_files, project2.watch_files);

        // Cache should have entries (common.hcl and app/terragrunt.hcl parsed, reused)
        let (entries, total_deps) = cache.stats();
        assert!(entries > 0, "Cache should have entries");

        // Log cache stats for demonstration
        println!("Cache stats after processing twice: {} files cached, {} total dependencies", entries, total_deps);
    }

    #[test]
    fn test_parallel_processing_shares_cache() {
        let cache = ParseCache::new();

        // Two projects that might share common files
        let projects = vec![
            processor_fixture_path("with_read_terragrunt_config/app"),
            processor_fixture_path("with_nested_read_config/app"),
        ];

        let results = process_all_projects(projects, &cache, false);

        // All should succeed
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| matches!(r, ProjectResult::Ok(_))), "All projects should process successfully");

        // Cache should have entries from both projects
        let (entries, total_deps) = cache.stats();
        assert!(entries > 0, "Cache should have entries");

        // Log cache stats for demonstration
        println!("Cache stats after parallel processing: {} files cached, {} total dependencies", entries, total_deps);
    }

    #[test]
    fn test_cache_stats() {
        let cache = ParseCache::new();
        let project_dir = processor_fixture_path("with_read_terragrunt_config/app");

        // Initially empty
        let (entries, total_deps) = cache.stats();
        assert_eq!(entries, 0);
        assert_eq!(total_deps, 0);

        // After processing, should have entries
        let _ = process_project_with_deps(&project_dir, &cache, false);

        let (entries_after, _total_deps_after) = cache.stats();
        assert!(entries_after > 0, "Cache should have entries after processing");
    }

    #[test]
    fn test_cache_with_circular_reference() {
        // Cache should not break circular reference detection
        let cache = ParseCache::new();
        let project_dir = processor_fixture_path("with_circular_reference/app");

        // Should complete without infinite loop even with cache
        let result = process_project_with_deps(&project_dir, &cache, false);
        assert!(result.is_ok(), "Should handle circular references with cache");
    }

    #[test]
    fn test_deps_resolved_relative_to_source_file() {
        // This test verifies that dependencies from included files are resolved
        // relative to the included file's directory, not the project directory.
        //
        // Structure:
        // with_read_terragrunt_config/
        //   app/
        //     terragrunt.hcl    -> reads ../common.hcl
        //   common.hcl          -> dependency "../shared/vpc"
        //
        // The dependency "../shared/vpc" in common.hcl should resolve to
        // "<root>/shared/vpc", NOT "app/../shared/vpc".
        //
        // Before fix: would resolve relative to app/ (wrong)
        // After fix: resolves relative to common.hcl's directory (correct)

        let cache = ParseCache::new();
        let project_dir = processor_fixture_path("with_read_terragrunt_config/app");

        let project = process_project_with_deps(&project_dir, &cache, false).expect("should process successfully");

        // Verify dependency from common.hcl is present
        // Dependencies are now absolute paths
        assert!(
            project.project_dependencies.iter().any(|d| d.ends_with("vpc")),
            "Should have vpc dependency from common.hcl. Got: {:?}",
            project.project_dependencies
        );

        // Verify dependency from app/terragrunt.hcl is present
        assert!(
            project.project_dependencies.iter().any(|d| d.ends_with("rds")),
            "Should have rds dependency from app/terragrunt.hcl. Got: {:?}",
            project.project_dependencies
        );

        // Verify watch file from common.hcl is present
        assert!(
            project.watch_files.iter().any(|f| f.ends_with("common.yaml")),
            "Should have common.yaml watch file from common.hcl. Got: {:?}",
            project.watch_files
        );

        // Both dependencies should be resolved correctly
        assert_eq!(project.project_dependencies.len(), 2, "Should have exactly 2 dependencies");
    }

    // ============== Terraform source detection tests ==============

    #[test]
    fn test_project_without_terraform_source_marked() {
        // Project with empty terragrunt.hcl (no terraform block, no includes)
        let cache = ParseCache::new();
        let project_dir = processor_fixture_path("empty_no_terraform");

        let project = process_project_with_deps(&project_dir, &cache, false).expect("should process successfully");

        // Should be marked as having no terraform source
        assert!(
            !project.has_terraform_source,
            "Project without terraform block should have has_terraform_source=false"
        );
    }

    #[test]
    fn test_project_with_terraform_source_marked() {
        // Project with terraform block
        let cache = ParseCache::new();
        let project_dir = processor_fixture_path("has_terraform_source");

        let project = process_project_with_deps(&project_dir, &cache, false).expect("should process successfully");

        // Should be marked as having terraform source
        assert!(project.has_terraform_source, "Project with terraform block should have has_terraform_source=true");
    }

    #[test]
    fn test_project_with_include_terraform_source_marked() {
        // Project that gets terraform source through include
        let cache = ParseCache::new();
        let project_dir = processor_fixture_path("with_include_deps/live/prod/app");

        let project = process_project_with_deps(&project_dir, &cache, false).expect("should process successfully");

        // Should be marked as having terraform source (from included file)
        assert!(
            project.has_terraform_source,
            "Project with terraform source in include should have has_terraform_source=true"
        );
    }

    #[test]
    fn test_project_with_empty_terraform_block_marked() {
        // Project with terraform {} block but no source attribute (uses generate blocks)
        // This should be marked as having a terraform block
        let cache = ParseCache::new();

        // Create a test fixture directory
        let project_dir = processor_fixture_path("empty_terraform_block");

        // This test will fail initially because we haven't created the fixture yet
        // and because has_terraform_source is only set when source attribute exists
        let project = process_project_with_deps(&project_dir, &cache, false).expect("should process successfully");

        // Should be marked as having terraform block
        assert!(
            project.has_terraform_source,
            "Project with empty terraform block should have has_terraform_source=true (uses generate blocks)"
        );
    }

    #[test]
    fn test_dependency_names_are_absolute_paths() {
        // This test verifies that dependencies are stored as absolute paths
        // in the Project struct, NOT as derived names.
        // The output module will convert paths to names using base_dir.
        //
        // Structure:
        // dependency_naming/
        //   platform/
        //     vpc/
        //     load_balancer/ -> depends on ../vpc
        //   apps/
        //     ecs_instances/ -> depends on ../../platform/vpc, ../../platform/load_balancer
        //
        // Before fix: ecs_instances.project_dependencies = ["platform_vpc", "platform_load_balancer"]
        // After fix: ecs_instances.project_dependencies = ["/abs/path/to/platform/vpc", "/abs/path/to/platform/load_balancer"]

        let cache = ParseCache::new();
        let fixture_root = processor_fixture_path("dependency_naming");
        let project_dir = fixture_root.join("apps/ecs_instances");

        let project = process_project_with_deps(&project_dir, &cache, false).expect("should process successfully");

        // Dependencies should be absolute paths, not derived names
        assert_eq!(project.project_dependencies.len(), 2, "Should have 2 dependencies");

        // Check that dependencies are absolute paths (contain full path components)
        for dep in &project.project_dependencies {
            assert!(dep.contains("platform"), "Dependency should be absolute path containing 'platform', got: {}", dep);
            assert!(dep.starts_with('/') || dep.contains(":\\"), "Dependency should be absolute path, got: {}", dep);
        }

        // Should have paths ending in vpc and load_balancer
        assert!(
            project.project_dependencies.iter().any(|d| d.ends_with("vpc")),
            "Should have vpc dependency. Got: {:?}",
            project.project_dependencies
        );
        assert!(
            project.project_dependencies.iter().any(|d| d.ends_with("load_balancer")),
            "Should have load_balancer dependency. Got: {:?}",
            project.project_dependencies
        );
    }

    // ============== Cascade Dependencies Tests (TDD - FAILING) ==============

    /// Test basic cascade behavior with a 3-level chain: A→B→C
    ///
    /// With cascade=true (default):
    /// - A should get dependencies: [B, C]
    /// - B should get dependencies: [C]
    /// - C should get dependencies: []
    ///
    /// Without cascade (direct only):
    /// - A should get dependencies: [B]
    /// - B should get dependencies: [C]
    /// - C should get dependencies: []
    #[test]
    fn test_cascade_basic_chain() {
        let cache = ParseCache::new();
        let fixture_root = processor_fixture_path("cascade/chain");

        // Test cascade=true (default behavior)
        let project_a_dir = fixture_root.join("a");
        let project_a = process_project_with_deps(&project_a_dir, &cache, true).expect("should process successfully");

        // A should have both B and C as dependencies (transitive closure)
        assert_eq!(
            project_a.project_dependencies.len(),
            2,
            "A should have 2 dependencies with cascade=true. Got: {:?}",
            project_a.project_dependencies
        );

        assert!(
            project_a.project_dependencies.iter().any(|d| d.ends_with("b")),
            "A should have direct dependency B. Got: {:?}",
            project_a.project_dependencies
        );

        assert!(
            project_a.project_dependencies.iter().any(|d| d.ends_with("c")),
            "A should have transitive dependency C with cascade=true. Got: {:?}",
            project_a.project_dependencies
        );

        // Verify B also has C
        let project_b_dir = fixture_root.join("b");
        let project_b = process_project_with_deps(&project_b_dir, &cache, true).expect("should process successfully");

        assert_eq!(
            project_b.project_dependencies.len(),
            1,
            "B should have 1 dependency. Got: {:?}",
            project_b.project_dependencies
        );

        assert!(
            project_b.project_dependencies.iter().any(|d| d.ends_with("c")),
            "B should have dependency C. Got: {:?}",
            project_b.project_dependencies
        );

        // Verify C has no dependencies
        let project_c_dir = fixture_root.join("c");
        let project_c = process_project_with_deps(&project_c_dir, &cache, true).expect("should process successfully");

        assert_eq!(
            project_c.project_dependencies.len(),
            0,
            "C should have no dependencies. Got: {:?}",
            project_c.project_dependencies
        );
    }

    /// Test cascade disabled: only direct dependencies should be included
    #[test]
    fn test_cascade_disabled_direct_only() {
        let cache = ParseCache::new();
        let fixture_root = processor_fixture_path("cascade/chain");

        // Test with cascade=false
        let project_a_dir = fixture_root.join("a");
        let project_a = process_project_with_deps(&project_a_dir, &cache, false).expect("should process successfully");

        // A should have ONLY B (direct dependency), not C
        assert_eq!(
            project_a.project_dependencies.len(),
            1,
            "A should have only 1 direct dependency with cascade=false. Got: {:?}",
            project_a.project_dependencies
        );

        assert!(
            project_a.project_dependencies.iter().any(|d| d.ends_with("b")),
            "A should have direct dependency B. Got: {:?}",
            project_a.project_dependencies
        );

        assert!(
            !project_a.project_dependencies.iter().any(|d| d.ends_with("c")),
            "A should NOT have transitive dependency C with cascade=false. Got: {:?}",
            project_a.project_dependencies
        );
    }

    /// Test diamond dependency pattern: A→B, A→C, B→D, C→D
    ///
    /// With cascade=true:
    /// - A should get dependencies: [B, C, D] (D appears via both B and C)
    /// - No duplicates should appear in the final list
    #[test]
    fn test_cascade_diamond_no_duplicates() {
        let cache = ParseCache::new();
        let fixture_root = processor_fixture_path("cascade/diamond");

        let project_a_dir = fixture_root.join("a");
        let project_a = process_project_with_deps(&project_a_dir, &cache, true).expect("should process successfully");

        // A should have B, C, and D (D deduplicated even though it comes from both B and C)
        assert_eq!(
            project_a.project_dependencies.len(),
            3,
            "A should have 3 unique dependencies (B, C, D). Got: {:?}",
            project_a.project_dependencies
        );

        // Verify each dependency appears exactly once
        let deps = &project_a.project_dependencies;
        assert!(deps.iter().filter(|d| d.ends_with("b")).count() == 1, "B should appear exactly once. Got: {:?}", deps);
        assert!(deps.iter().filter(|d| d.ends_with("c")).count() == 1, "C should appear exactly once. Got: {:?}", deps);
        assert!(
            deps.iter().filter(|d| d.ends_with("d")).count() == 1,
            "D should appear exactly once (deduplicated). Got: {:?}",
            deps
        );
    }

    /// Watch files are scoped to the unit's own sources — transitive
    /// dependencies' watch_files are NOT inherited (change-propagation across
    /// the DAG is handled in `crate::changes` via dependency edges).
    ///
    /// Structure:
    /// - A depends on B
    /// - B depends on C and reads config.yaml
    /// - C reads data.yaml
    #[test]
    fn test_cascade_does_not_inherit_watch_files() {
        let cache = ParseCache::new();
        let fixture_root = processor_fixture_path("cascade/with_watch_files");

        let project_a_dir = fixture_root.join("a");
        let project_a = process_project_with_deps(&project_a_dir, &cache, true).expect("should process successfully");

        // A should have transitive dependencies B and C (cascade=true still
        // flattens project_dependencies).
        assert_eq!(
            project_a.project_dependencies.len(),
            2,
            "A should have 2 transitive dependencies. Got: {:?}",
            project_a.project_dependencies
        );

        // A must NOT inherit watch files from B or C.
        assert!(
            !project_a.watch_files.iter().any(|f| f.ends_with("config.yaml")),
            "A must not inherit config.yaml from B. Got: {:?}",
            project_a.watch_files
        );

        assert!(
            !project_a.watch_files.iter().any(|f| f.ends_with("data.yaml")),
            "A must not inherit data.yaml from C. Got: {:?}",
            project_a.watch_files
        );

        // cascade=false must also keep watch_files lean.
        let cache_no_cascade = ParseCache::new();
        let project_a_no_cascade =
            process_project_with_deps(&project_a_dir, &cache_no_cascade, false).expect("should process successfully");

        assert!(
            !project_a_no_cascade.watch_files.iter().any(|f| f.ends_with("config.yaml")),
            "A should NOT have config.yaml from B with cascade=false. Got: {:?}",
            project_a_no_cascade.watch_files
        );

        assert!(
            !project_a_no_cascade.watch_files.iter().any(|f| f.ends_with("data.yaml")),
            "A should NOT have data.yaml from C with cascade=false. Got: {:?}",
            project_a_no_cascade.watch_files
        );
    }

    /// Test that circular dependencies don't cause infinite loops with cascade
    ///
    /// Structure: A→B→C→A (circular)
    ///
    /// With cascade=true:
    /// - Should detect the cycle and not loop infinitely
    /// - Should collect all reachable dependencies without stack overflow
    #[test]
    fn test_cascade_circular_no_infinite_loop() {
        let cache = ParseCache::new();
        let fixture_root = processor_fixture_path("cascade/circular");

        let project_a_dir = fixture_root.join("a");

        // Should complete without hanging or stack overflow
        let result = process_project_with_deps(&project_a_dir, &cache, true);

        // Should succeed (not hang or panic)
        assert!(result.is_ok(), "Should handle circular dependencies with cascade enabled");

        let project_a = result.unwrap();

        // Should have detected and handled the circular reference
        // Dependencies should include at least B and C, but should be finite
        assert!(
            project_a.project_dependencies.len() >= 2,
            "Should have collected some dependencies before detecting cycle. Got: {:?}",
            project_a.project_dependencies
        );

        assert!(
            project_a.project_dependencies.len() <= 3,
            "Should not have infinite dependencies due to cycle detection. Got: {:?}",
            project_a.project_dependencies
        );
    }

    /// Test cascade with complex multi-level dependencies
    ///
    /// This tests the transitive closure works correctly across multiple levels
    /// and that deduplication happens properly.
    #[test]
    fn test_cascade_complex_transitive_closure() {
        let cache = ParseCache::new();
        let fixture_root = processor_fixture_path("cascade/diamond");

        // Test each node to verify correct transitive closure
        let project_a_dir = fixture_root.join("a");
        let project_a = process_project_with_deps(&project_a_dir, &cache, true).expect("should process successfully");

        // A → [B, C] direct, D transitive via both
        assert_eq!(project_a.project_dependencies.len(), 3);

        let project_b_dir = fixture_root.join("b");
        let project_b = process_project_with_deps(&project_b_dir, &cache, true).expect("should process successfully");

        // B → [D] direct
        assert_eq!(
            project_b.project_dependencies.len(),
            1,
            "B should have 1 dependency. Got: {:?}",
            project_b.project_dependencies
        );

        let project_c_dir = fixture_root.join("c");
        let project_c = process_project_with_deps(&project_c_dir, &cache, true).expect("should process successfully");

        // C → [D] direct
        assert_eq!(
            project_c.project_dependencies.len(),
            1,
            "C should have 1 dependency. Got: {:?}",
            project_c.project_dependencies
        );

        let project_d_dir = fixture_root.join("d");
        let project_d = process_project_with_deps(&project_d_dir, &cache, true).expect("should process successfully");

        // D → [] no dependencies
        assert_eq!(
            project_d.project_dependencies.len(),
            0,
            "D should have no dependencies. Got: {:?}",
            project_d.project_dependencies
        );
    }
}
