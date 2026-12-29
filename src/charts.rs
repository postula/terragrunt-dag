//! Track repository-local Helm chart directories used by Terragrunt and Terraform.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::RwLock;

use camino::{Utf8Path, Utf8PathBuf};
use hcl::eval::{Context, Evaluate};
use hcl::{Expression, Value};

use crate::parser::{PathExpr, extract_path_expr, is_remote_path};
use crate::resolver::{ResolveContext, normalize_path};

const METADATA: &str = "Chart.yaml";

#[derive(Default)]
pub(crate) struct ChartCache {
    modules: RwLock<HashMap<Utf8PathBuf, Vec<Utf8PathBuf>>>,
    changed_metadata: RwLock<HashSet<Utf8PathBuf>>,
}

impl ChartCache {
    pub(crate) fn set_changed_files(&self, files: &HashSet<PathBuf>) {
        // A deleted chart no longer has metadata on disk.
        *self.changed_metadata.write().unwrap() = files
            .iter()
            .filter_map(|p| Utf8Path::from_path(p))
            .filter(|p| p.file_name() == Some(METADATA))
            .map(Utf8Path::to_owned)
            .collect();
    }

    fn is_chart(&self, dir: &Utf8Path) -> bool {
        let metadata = dir.join(METADATA);
        metadata.is_file() || self.changed_metadata.read().unwrap().contains(&metadata)
    }

    pub(crate) fn input_watches(&self, paths: &[PathExpr], ctx: &ResolveContext, watches: &mut Vec<Utf8PathBuf>) {
        for expr in paths {
            for path in ctx.resolve_all(expr) {
                if ctx.repo_root().is_some_and(|root| path.starts_with(root)) && self.is_chart(&path) {
                    watches.push(path.join("**/*"));
                }
            }
        }
    }

    pub(crate) fn module_watches(
        &self,
        module: &Utf8Path,
        root: &Utf8Path,
        inputs: &[PathExpr],
        watches: &mut Vec<Utf8PathBuf>,
    ) {
        // A relative input can be interpreted from Terraform's working directory.
        // Keep per-unit inputs out of the shared module cache.
        for input in inputs {
            if let PathExpr::Literal(raw) = input
                && Utf8Path::new(raw).is_relative()
            {
                let path = normalize_path(&module.join(raw));
                if path.starts_with(root) && self.is_chart(&path) {
                    watches.push(path.join("**/*"));
                }
            }
        }
        if let Some(paths) = self.modules.read().unwrap().get(module) {
            watches.extend_from_slice(paths);
            return;
        }
        let paths = self.scan_modules(module, root);
        watches.extend_from_slice(&paths);
        self.modules.write().unwrap().insert(module.to_owned(), paths);
    }

    fn scan_modules(&self, module: &Utf8Path, root: &Utf8Path) -> Vec<Utf8PathBuf> {
        let mut paths = Vec::new();
        let mut pending = vec![module.to_owned()];
        let mut seen = HashSet::new();
        while let Some(dir) = pending.pop() {
            let Ok(dir) = dir.canonicalize_utf8() else {
                continue;
            };
            if !dir.starts_with(root) || !seen.insert(dir.clone()) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut ctx = Context::new();
            ctx.declare_var("path", hcl::value!({ module = (dir.as_str()) }));
            for entry in entries.flatten() {
                let file = entry.path();
                if file.extension().is_none_or(|ext| ext != "tf") || !entry.file_type().is_ok_and(|t| t.is_file()) {
                    continue;
                }
                let Some(body) = terraform_body(&file) else {
                    continue;
                };
                for block in body.blocks() {
                    let attribute = match block.identifier() {
                        "module" => "source",
                        "resource" if block.labels().first().is_some_and(|l| l.as_str() == "helm_release") => "chart",
                        _ => continue,
                    };
                    let Some(expr) = block.body().attributes().find(|a| a.key() == attribute) else {
                        continue;
                    };
                    let Ok(Value::String(raw)) = expr.expr().evaluate(&ctx) else {
                        continue;
                    };
                    if is_remote_path(Utf8Path::new(&raw)) || raw.is_empty() {
                        continue;
                    }
                    let explicit = raw.starts_with("./") || raw.starts_with("../") || Utf8Path::new(&raw).is_absolute();
                    let path = normalize_path(&dir.join(&raw));
                    if !path.starts_with(root) || path == root {
                        continue;
                    }
                    if attribute == "source" {
                        if explicit {
                            pending.push(path);
                        }
                    } else if explicit
                        || (!block.body().attributes().any(|a| a.key() == "repository") && self.is_chart(&path))
                    {
                        paths.push(path.join("**/*"));
                    }
                }
            }
        }
        paths.sort();
        paths.dedup();
        paths
    }
}

fn terraform_body(file: &std::path::Path) -> Option<hcl::Body> {
    let text = std::fs::read_to_string(file).ok()?;
    if !text.contains("helm_release") && !text.lines().any(|l| l.trim_start().starts_with("module")) {
        return None;
    }
    text.parse()
        .map_err(|_| {
            eprintln!("Warning: could not parse {} for local chart references", file.display());
        })
        .ok()
}

// Input names are arbitrary. Collect path expressions, then require Helm metadata
// before treating any of them as a chart.
pub(crate) fn input_paths(expr: &Expression, paths: &mut Vec<PathExpr>) {
    match expr {
        Expression::Array(items) => items.iter().for_each(|item| input_paths(item, paths)),
        Expression::Object(items) => items.iter().for_each(|(_, item)| input_paths(item, paths)),
        Expression::String(s) if s.contains('/') && !is_remote_path(Utf8Path::new(s)) => {
            paths.push(extract_path_expr(expr))
        }
        Expression::TemplateExpr(_) => paths.push(extract_path_expr(expr)),
        Expression::Traversal(_) => {
            if let path @ PathExpr::ValuesRef(_) = extract_path_expr(expr) {
                paths.push(path);
            }
        }
        Expression::Conditional(cond) => {
            input_paths(&cond.true_expr, paths);
            input_paths(&cond.false_expr, paths);
        }
        Expression::FuncCall(call) if call.name.name.as_str() == "merge" => {
            call.args.iter().for_each(|item| input_paths(item, paths));
        }
        _ => {}
    }
}
