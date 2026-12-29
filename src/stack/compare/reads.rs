//! Collect statically visible stack value reads from a unit and its included HCL.

use std::collections::HashSet;

use camino::Utf8Path;
use hcl::Value;
use hcl::edit::expr::{Expression, FuncCall, TraversalOperator};
use hcl::edit::structure::Block;
use hcl::edit::visit::{self, Visit};

use crate::parser::{PathExpr, extract_path_expr};
use crate::resolver::{ResolveContext, find_repo_root};

#[derive(Default)]
struct Reads {
    paths: HashSet<Vec<String>>,
    configs: Vec<PathExpr>,
    whole: bool,
}

impl Reads {
    fn config(&mut self, expr: Option<&Expression>) {
        let Some(expr) = expr else {
            self.whole = true;
            return;
        };
        let path = extract_path_expr(&expr.clone().into());
        // The general resolver is best effort. Only follow paths whose complete
        // target we know here, since an omitted include can read any input.
        let known = match &path {
            PathExpr::Literal(_) => true,
            PathExpr::FindInParentFolders(Some(_)) => matches!(expr, Expression::FuncCall(f) if f.args.len() == 1),
            PathExpr::Interpolation(parts) => {
                parts.iter().all(|p| matches!(p, PathExpr::Literal(_) | PathExpr::GetRepoRoot))
            }
            _ => false,
        };
        if known {
            self.configs.push(path);
        } else {
            self.whole = true;
        }
    }
}

fn value_path(expr: &Expression) -> Option<Vec<String>> {
    match expr {
        Expression::Variable(name) if name.as_str() == "values" => Some(Vec::new()),
        Expression::Parenthesis(p) => value_path(p.inner()),
        Expression::Traversal(t) => {
            let mut path = value_path(&t.expr)?;
            for op in &t.operators {
                match op.value() {
                    TraversalOperator::GetAttr(name) => path.push(name.as_str().to_owned()),
                    TraversalOperator::Index(Expression::String(key)) => path.push(key.value().clone()),
                    _ => return None,
                }
            }
            Some(path)
        }
        _ => None,
    }
}

impl Visit for Reads {
    fn visit_expr(&mut self, expr: &Expression) {
        if let Some(path) = value_path(expr) {
            if path.is_empty() {
                self.whole = true;
            } else {
                self.paths.insert(path);
            }
        } else {
            // Dynamic traversals recurse to their root, including a bare
            // `values` when we cannot prove which branch is used.
            visit::visit_expr(self, expr);
        }
    }

    fn visit_func_call(&mut self, call: &FuncCall) {
        let name = call.name.name.as_str();
        if name == "lookup"
            && !call.name.is_namespaced()
            && let Some(mut path) = call.args.get(0).and_then(value_path)
            && let Some(Expression::String(key)) = call.args.get(1)
        {
            path.push(key.value().clone());
            self.paths.insert(path);
            for default in call.args.iter().skip(2) {
                self.visit_expr(default);
            }
            return;
        }
        match name {
            "read_terragrunt_config" => self.config(call.args.get(0)),
            // A subprocess or an opaque file read can consume the generated
            // values file without ever referring to the HCL variable.
            "run_cmd" => self.whole = true,
            "file" | "filebase64" | "read_tfvars_file" | "templatefile" => {
                if !matches!(call.args.get(0), Some(Expression::String(s))
                    if Utf8Path::new(s.as_str()).file_name() != Some("terragrunt.values.hcl"))
                {
                    self.whole = true;
                }
            }
            _ => {}
        }
        visit::visit_func_call(self, call);
    }

    fn visit_block(&mut self, block: &Block) {
        if block.ident.as_str() == "include" {
            self.config(block.body.get_attribute("path").map(|attr| &attr.value));
        }
        visit::visit_block(self, block);
    }
}

fn paths(dir: &Utf8Path, source: &Utf8Path) -> Option<HashSet<Vec<String>>> {
    let root = find_repo_root(dir)?;
    let generated = dir.join("terragrunt.hcl");
    let project = if generated.try_exists().ok()? {
        dir
    } else {
        source
    };
    let mut pending = vec![project.join("terragrunt.hcl")];
    let mut seen = HashSet::new();
    let mut reads = Reads::default();
    while let Some(file) = pending.pop() {
        let file = file.canonicalize_utf8().ok()?;
        if !file.starts_with(&root) || !file.is_file() || file.file_name() == Some("terragrunt.values.hcl") {
            return None;
        }
        if !seen.insert(file.clone()) {
            continue;
        }
        let body = crate::parser_compat::parse(&std::fs::read_to_string(&file).ok()?).ok()?;
        reads.visit_body(&body);
        if reads.whole {
            return None;
        }
        let ctx = ResolveContext::for_included_config(file.parent()?.to_owned(), project.to_owned());
        for path in reads.configs.drain(..) {
            let target = ctx.resolve(&path)?;
            if let PathExpr::FindInParentFolders(_) = path
                && project != dir
                && let Some(materialized) = ResolveContext::new(dir.to_owned()).resolve(&path)
                && materialized != target
            {
                return None;
            }
            pending.push(target);
        }
    }
    Some(reads.paths)
}

fn equal_at(mut old: &Value, mut new: &Value, path: &[String]) -> bool {
    for key in path {
        let (Value::Object(a), Value::Object(b)) = (old, new) else {
            return old == new;
        };
        match (a.get(key), b.get(key)) {
            (Some(a), Some(b)) => (old, new) = (a, b),
            (None, None) => return true,
            _ => return false,
        }
    }
    old == new
}

/// Ignore a difference only when both consumers agree on their static reads.
pub(super) fn unchanged(
    old_dir: &Utf8Path,
    old_source: &Utf8Path,
    old: &Option<Value>,
    dir: &Utf8Path,
    source: &Utf8Path,
    new: &Option<Value>,
) -> bool {
    if old == new {
        return true;
    }
    let (Some(old), Some(new)) = (old, new) else {
        return false;
    };
    let Some(keys) = paths(dir, source) else {
        return false;
    };
    // A changed consumer must never lose a read just because it disappeared at HEAD.
    paths(old_dir, old_source).as_ref() == Some(&keys) && keys.iter().all(|path| equal_at(old, new, path))
}
