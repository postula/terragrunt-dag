//! Discover static repository-local file and directory references in HCL.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::RwLock;

use camino::{Utf8Path, Utf8PathBuf};
use hcl::Value;
use hcl::edit::expr::{Expression, FuncCall};
use hcl::edit::structure::Block;
use hcl::edit::visit::{self, Visit};
use hcl::eval::{Context, Evaluate};

use crate::parser::{PathExpr, extract_path_expr, is_remote_path};
use crate::resolver::{ResolveContext, normalize_path};

#[derive(Clone, Debug)]
enum Usage {
    Inferred,
    File,
    FileSet(Option<String>),
    Mark,
    Glob,
    Module,
    Chart,
}

#[derive(Clone, Debug)]
pub(crate) struct Reference {
    expr: hcl::Expression,
    usage: Usage,
}

#[derive(Default)]
struct References(Vec<Reference>);

impl References {
    fn push(&mut self, expr: &Expression, usage: Usage) {
        if let Expression::FuncCall(call) = expr
            && call.name.name.as_str() == "abspath"
            && let Some(inner) = call.args.get(0)
        {
            return self.push(inner, usage);
        }
        self.0.push(Reference {
            expr: expr.clone().into(),
            usage,
        });
    }
}

impl Visit for References {
    fn visit_expr(&mut self, expr: &Expression) {
        match expr {
            Expression::String(s) if s.contains('/') => self.push(expr, Usage::Inferred),
            Expression::StringTemplate(_) => {
                self.push(expr, Usage::Inferred);
                visit::visit_expr(self, expr);
            }
            Expression::Variable(v) if v.as_str() == "values" => self.push(expr, Usage::Inferred),
            Expression::Traversal(t) if matches!(&t.expr, Expression::Variable(v) if v.as_str() == "values") => {
                self.push(expr, Usage::Inferred);
            }
            _ => visit::visit_expr(self, expr),
        }
    }

    fn visit_func_call(&mut self, call: &FuncCall) {
        let usage = match call.name.name.as_str() {
            "file"
            | "filebase64"
            | "fileexists"
            | "filemd5"
            | "filesha1"
            | "filesha256"
            | "filesha512"
            | "filebase64sha256"
            | "filebase64sha512"
            | "templatefile"
            | "read_tfvars_file"
            | "read_terragrunt_config"
            | "sops_decrypt_file" => Usage::File,
            "trim" | "trimprefix" | "trimsuffix" => {
                // A prefix, suffix or character set can look like a local directory.
                for (i, arg) in call.args.iter().enumerate() {
                    if i != 1 || !matches!(arg, Expression::String(_)) {
                        self.visit_expr(arg);
                    }
                }
                return;
            }
            "mark_as_read" => Usage::Mark,
            "mark_glob_as_read" => {
                // An optional boundary precedes the pattern. Our limit remains the Git root.
                if let Some(pattern) = call.args.iter().last() {
                    self.push(pattern, Usage::Glob);
                }
                return;
            }
            "fileset" => Usage::FileSet(match call.args.get(1) {
                Some(Expression::String(s)) => Some(s.value().clone()),
                _ => None,
            }),
            "find_in_parent_folders" => {
                self.push(&Expression::FuncCall(Box::new(call.clone())), Usage::File);
                return;
            }
            _ => return visit::visit_func_call(self, call),
        };
        if let Some(first) = call.args.get(0) {
            self.push(first, usage);
        }
        // A fileset pattern is relative to the first argument, never to the module.
        if call.name.name.as_str() != "fileset" {
            for arg in call.args.iter().skip(1) {
                self.visit_expr(arg);
            }
        }
    }

    fn visit_block(&mut self, block: &Block) {
        let module = block.ident.as_str() == "module";
        let release =
            block.ident.as_str() == "resource" && block.labels.first().is_some_and(|l| l.as_str() == "helm_release");
        for attr in block.body.attributes() {
            match attr.key.as_str() {
                "source" if module => self.push(&attr.value, Usage::Module),
                "chart" if release && block.body.get_attribute("repository").is_none() => {
                    self.push(&attr.value, Usage::Chart)
                }
                _ => self.visit_expr(&attr.value),
            }
        }
        for nested in block.body.blocks() {
            self.visit_block(nested);
        }
    }
}

pub(crate) fn collect(body: &hcl::Body) -> Vec<Reference> {
    let mut refs = References::default();
    for attr in body.attributes().filter(|a| a.key() == "inputs") {
        refs.visit_expr(&attr.expr().clone().into());
    }
    for block in body.blocks().filter(|b| matches!(b.identifier(), "locals" | "generate" | "terraform")) {
        for attr in block.body().attributes().filter(|a| block.identifier() != "terraform" || a.key() != "source") {
            refs.visit_expr(&attr.expr().clone().into());
        }
        for child in block.body().blocks() {
            refs.visit_block(&child.clone().into());
        }
    }
    refs.0
}

#[derive(Default)]
pub(crate) struct PathCache {
    modules: RwLock<HashMap<Utf8PathBuf, Vec<Utf8PathBuf>>>,
    changed: RwLock<BTreeSet<Utf8PathBuf>>,
}

impl PathCache {
    pub(crate) fn set_changed_files(&self, files: &HashSet<PathBuf>) {
        *self.changed.write().unwrap() =
            files.iter().filter_map(|p| Utf8Path::from_path(p).map(Utf8Path::to_owned)).collect();
        self.modules.write().unwrap().clear();
    }

    fn watch(&self, path: Utf8PathBuf, root: &Utf8Path, usage: &Usage, watches: &mut Vec<Utf8PathBuf>) {
        let path = normalize_path(&path);
        if matches!(usage, Usage::Glob | Usage::FileSet(Some(_))) {
            let pattern = match usage {
                Usage::FileSet(Some(pattern)) => normalize_path(&path.join(pattern)),
                // Terragrunt requires a directory between the separators. Terraform
                // fileset and glob::Pattern also allow zero directories there.
                Usage::Glob => Utf8PathBuf::from(path.as_str().replace("/**/", "/*/**/")),
                _ => path,
            };
            if pattern.starts_with(root) && pattern != root && !pattern.starts_with(root.join(".git")) {
                // Brace alternatives are outside glob::Pattern's syntax. Watch
                // the containing directory rather than miss a matching file.
                if pattern.as_str().contains('{') || glob::Pattern::new(pattern.as_str()).is_err() {
                    let prefix: Utf8PathBuf =
                        pattern.components().take_while(|c| !c.as_str().contains(['*', '?', '[', '{'])).collect();
                    if prefix.starts_with(root) {
                        watches.push(prefix.join("**/*"));
                    }
                } else {
                    watches.push(pattern);
                }
            }
            return;
        }
        if !path.starts_with(root) || path == root || path.starts_with(root.join(".git")) {
            return;
        }
        // The diff still contains the original paths for deleted or renamed files.
        let directory = if path.exists() {
            if !path.canonicalize_utf8().is_ok_and(|p| p.starts_with(root)) {
                return;
            }
            path.is_dir()
        } else {
            let changed = self.changed.read().unwrap();
            match changed.range(path.clone()..).next() {
                Some(file) if file.starts_with(&path) => file != &path,
                _ => return,
            }
        };
        watches.push(if directory {
            path.join("**/*")
        } else {
            path
        });
    }

    pub(crate) fn config_watches(&self, refs: &[Reference], ctx: &ResolveContext, watches: &mut Vec<Utf8PathBuf>) {
        let Some(root) = ctx.repo_root() else {
            return;
        };
        for reference in refs {
            let expr = match &reference.expr {
                hcl::Expression::Variable(name) if name.as_str() == "values" => PathExpr::ValuesRef(Vec::new()),
                _ => extract_path_expr(&reference.expr),
            };
            let dir = if matches!(reference.usage, Usage::Mark | Usage::Glob) {
                &ctx.project_dir
            } else {
                &ctx.config_dir
            };
            match &expr {
                PathExpr::Literal(raw) => {
                    if candidate(raw, &reference.usage) {
                        self.watch(dir.join(raw), root, &reference.usage, watches);
                    }
                }
                PathExpr::ValuesRef(keys) => {
                    if let Some(value) =
                        ctx.values.as_ref().and_then(|v| keys.iter().try_fold(v, |v, key| v.as_object()?.get(key)))
                    {
                        self.value_watches(value, dir, root, &reference.usage, watches);
                    }
                }
                PathExpr::HclExpr(_) => {}
                _ => {
                    for path in ctx.resolve_all(&expr) {
                        self.watch(dir.join(path), root, &reference.usage, watches);
                    }
                }
            }
        }
    }

    fn value_watches(
        &self,
        value: &Value,
        dir: &Utf8Path,
        root: &Utf8Path,
        usage: &Usage,
        watches: &mut Vec<Utf8PathBuf>,
    ) {
        match value {
            Value::String(raw) if candidate(raw, usage) => self.watch(dir.join(raw), root, usage, watches),
            Value::Array(items) => items.iter().for_each(|v| self.value_watches(v, dir, root, usage, watches)),
            Value::Object(map) => map.values().for_each(|v| self.value_watches(v, dir, root, usage, watches)),
            _ => {}
        }
    }

    pub(crate) fn module_watches(
        &self,
        module: &Utf8Path,
        root: &Utf8Path,
        inputs: &[Reference],
        watches: &mut Vec<Utf8PathBuf>,
    ) {
        // Relative inputs can be interpreted from Terraform's working directory.
        // Keep per-unit inputs out of the shared module cache.
        for input in inputs {
            if let hcl::Expression::String(raw) = &input.expr
                && matches!(input.usage, Usage::Inferred)
                && candidate(raw, &input.usage)
                && Utf8Path::new(raw).is_relative()
            {
                self.watch(module.join(raw), root, &input.usage, watches);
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
            ctx.declare_var("path", hcl::value!({ module = (dir.as_str()), root = (module.as_str()) }));
            for entry in entries.flatten() {
                let file = entry.path();
                if file.extension().is_none_or(|ext| ext != "tf") || !entry.file_type().is_ok_and(|t| t.is_file()) {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(&file) else {
                    continue;
                };
                let Ok(body) = crate::parser_compat::parse(&text) else {
                    eprintln!("Warning: could not parse {} for local file references", file.display());
                    continue;
                };
                let mut refs = References::default();
                refs.visit_body(&body);
                for reference in refs.0 {
                    let Ok(Value::String(raw)) = reference.expr.evaluate(&ctx) else {
                        continue;
                    };
                    if !candidate(&raw, &reference.usage) {
                        continue;
                    }
                    // Terraform file functions use the root working directory.
                    // Local module sources are relative to the declaring module.
                    let base = match reference.usage {
                        Usage::File | Usage::FileSet(_) => module,
                        _ => &dir,
                    };
                    let path = normalize_path(&base.join(&raw));
                    if matches!(reference.usage, Usage::Module) {
                        if path.starts_with(root) && path != root {
                            paths.push(path.join("*.tf*"));
                            pending.push(path);
                        }
                    } else {
                        self.watch(path, root, &reference.usage, &mut paths);
                    }
                }
            }
        }
        paths.sort();
        paths.dedup();
        paths
    }
}

fn candidate(raw: &str, usage: &Usage) -> bool {
    if raw.is_empty() || is_remote_path(Utf8Path::new(raw)) || raw.contains(['\n', '\r', '\0']) {
        return false;
    }
    match usage {
        Usage::Module => raw.starts_with("./") || raw.starts_with("../") || Utf8Path::new(raw).is_absolute(),
        Usage::Inferred => raw.contains('/'),
        _ => true,
    }
}
