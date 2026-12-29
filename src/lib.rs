//! terragrunt-dag - Generate dependency graph for terragrunt projects
//!
//! This crate provides tools to parse terragrunt monorepos and output
//! project dependencies in various formats (JSON, YAML, Atlantis, Digger).

pub mod changes;
pub mod cycle;
pub mod discovery;
pub mod hcl_eval;
mod local_paths;
pub mod output;
pub mod parser;
mod parser_compat;
pub mod processor;
pub mod project;
pub mod resolver;
pub mod stack;

// Re-export main types for convenience
pub use cycle::{Cycle, CycleDetectionResult, DependencyEdge, EdgeType, analyze_cycles, detect_cycles, report_cycles};
pub use output::{OutputConfig, OutputError, OutputFormat, generate_output};
pub use processor::{ParseCache, ProcessError, ProjectResult, process_all_projects};
pub use project::Project;
