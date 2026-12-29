//! Compare synthetic units with their inputs at the Git merge base.

mod reads;

use std::collections::{HashMap, HashSet};
use std::io::{self, Error};
use std::path::PathBuf;
use std::process::Command;

use camino::{Utf8Path, Utf8PathBuf};
use hcl::Value;

use super::{ExpandedDiscovery, expand_inner};
use crate::changes::git_toplevel;
use crate::discovery::{DiscoveredFiles, discover_files};
use crate::processor::ParseCache;
use crate::resolver::ResolveOptions;

#[derive(Default)]
pub(super) struct Snapshot {
    leaves: HashMap<Utf8PathBuf, (Utf8PathBuf, Option<Value>)>,
    pub(super) incomplete: bool,
    pub(super) failed: bool,
}

impl Snapshot {
    pub(super) fn record(&mut self, dir: &Utf8Path, source: Utf8PathBuf, values: Option<Value>) {
        self.leaves.insert(dir.to_owned(), (source, values));
    }
}

/// Git paths and stack unit identities are separate so a directory watch
/// cannot turn a sibling's input change into a file change.
#[derive(Default)]
pub struct StackChanges {
    pub files: HashSet<PathBuf>,
    pub units: HashSet<String>,
}

/// Expand HEAD and compare each unit to its merge-base inputs.
/// Returns no change filter on uncertainty, or an error if HEAD cannot be enumerated.
pub fn expand_against(
    root: &Utf8Path,
    base_ref: &str,
    files: DiscoveredFiles,
    cache: &ParseCache,
    options: ResolveOptions,
) -> io::Result<(ExpandedDiscovery, Option<StackChanges>)> {
    let diff = diff(root, base_ref);
    if let Ok((_, _, files)) = &diff {
        cache.set_changed_files(files);
    }
    let mut head = Snapshot::default();
    let expanded = expand_inner(files.units, &files.stack_files, cache, options, Some(&mut head));
    if head.incomplete || expanded.eval_report.source_path_failures > 0 {
        return Err(Error::other("cannot enumerate HEAD stack declarations for --compare-stack-values"));
    }
    let comparison = if !head.failed && expanded.eval_report.is_empty() && !cache.has_unresolved_dependencies() {
        diff.and_then(|(repo, base, paths)| {
            if let Some(generated) = &cache.generated {
                let tree = generated
                    .base
                    .as_ref()
                    .ok_or_else(|| Error::other("missing generated merge base"))?
                    .canonicalize_utf8()?;
                if tree == repo
                    || git_toplevel(tree.as_std_path())? != tree.as_std_path()
                    || git(&tree, &["rev-parse", "--verify", "HEAD"], None)?.trim() != base
                {
                    return Err(Error::other("expected an independent checkout of the merge base"));
                }
                check_clean(&tree)?;
                let previous = ParseCache::with_generated_values(&tree, None)?;
                return compare_tree(root, &repo, &tree, paths, head, options, &previous);
            }
            compare(root, &repo, &base, paths, head, options)
        })
    } else {
        Err(Error::other("HEAD stack evaluation failed"))
    };
    let changed = comparison
        .map_err(|e| {
            eprintln!("Warning: stack comparison failed, treating all units as changed: {e}");
        })
        .ok();
    Ok((expanded, changed))
}

fn git(repo: &Utf8Path, args: &[&str], index: Option<&Utf8Path>) -> io::Result<String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(repo).args(["-c", "core.fsmonitor=false"]).args(args);
    if let Some(path) = index {
        command.env("GIT_INDEX_FILE", path);
    }
    let output = command.output()?;
    if !output.status.success() {
        return Err(Error::other(format!("git {} failed: {}", args[0], String::from_utf8_lossy(&output.stderr))));
    }
    String::from_utf8(output.stdout).map_err(Error::other)
}

fn check_clean(repo: &Utf8Path) -> io::Result<()> {
    // The evaluator reads the working tree. A tracked edit can mask a change
    // committed on the branch, so only narrow a clean checkout.
    if !git(repo, &["diff", "--no-ext-diff", "--no-textconv", "--name-only", "-z", "HEAD", "--"], None)?.is_empty() {
        return Err(Error::other("tracked files differ from HEAD"));
    }
    Ok(())
}

fn diff(root: &Utf8Path, base_ref: &str) -> io::Result<(Utf8PathBuf, String, HashSet<PathBuf>)> {
    let repo = Utf8PathBuf::from_path_buf(git_toplevel(root.as_std_path())?)
        .map_err(|_| Error::other("non-UTF-8 Git root"))?;
    check_clean(&repo)?;
    let bases = git(&repo, &["merge-base", "--all", "--", base_ref, "HEAD"], None)?;
    let base = bases.trim();
    if base.lines().count() != 1 {
        return Err(Error::other("expected exactly one merge base"));
    }
    let paths = git(&repo, &["diff", "--name-only", "--no-renames", "-z", base, "HEAD", "--"], None)?;
    let changed = paths.split_terminator('\0').map(|p| repo.join(p).into_std_path_buf()).collect();
    Ok((repo, base.to_owned(), changed))
}

fn compare(
    root: &Utf8Path,
    repo: &Utf8Path,
    base: &str,
    changed: HashSet<PathBuf>,
    head: Snapshot,
    options: ResolveOptions,
) -> io::Result<StackChanges> {
    if head.leaves.is_empty() {
        return Ok(StackChanges {
            files: changed,
            ..Default::default()
        });
    }

    // Use a private index so neither the caller's index nor Git's worktree
    // registry needs to be changed or restored, even on early returns.
    let temp = tempfile::tempdir()?;
    let temp = Utf8Path::from_path(temp.path())
        .ok_or_else(|| Error::other("non-UTF-8 temporary path"))?
        .canonicalize_utf8()?;
    let index = temp.join("index");
    let tree = temp.join("tree");
    std::fs::create_dir(&tree)?;
    git(repo, &["read-tree", "--no-sparse-checkout", base], Some(&index))?;
    git(repo, &["checkout-index", "--all", &format!("--prefix={tree}/")], Some(&index))?;
    // The HCL resolver uses this marker for get_repo_root().
    std::fs::create_dir(tree.join(".git"))?;
    compare_tree(root, repo, &tree, changed, head, options, &ParseCache::new())
}

fn compare_tree(
    root: &Utf8Path,
    repo: &Utf8Path,
    tree: &Utf8Path,
    changed: HashSet<PathBuf>,
    head: Snapshot,
    options: ResolveOptions,
    cache: &ParseCache,
) -> io::Result<StackChanges> {
    let scan = tree.join(root.strip_prefix(repo).map_err(Error::other)?);
    if let Some(generated) = &cache.generated {
        generated.check(&scan)?;
    }
    let mut previous = Snapshot::default();
    if scan.try_exists()? {
        let files = discover_files(&scan)?;
        let expanded = expand_inner(files.units, &files.stack_files, cache, options, Some(&mut previous));
        if previous.incomplete
            || previous.failed
            || !expanded.eval_report.is_empty()
            || cache.has_unresolved_dependencies()
        {
            return Err(Error::other("merge-base stack evaluation failed"));
        }
    }

    let mut units = HashSet::new();
    for (dir, (source, values)) in head.leaves {
        let key = tree.join(dir.strip_prefix(repo).map_err(Error::other)?);
        if let Some((old_source, mut old_values)) = previous.leaves.remove(&key) {
            if let Some(value) = &mut old_values {
                relocate(value, tree, repo);
            }
            let same_inputs = if cache.generated.is_some() {
                old_values == values
            } else {
                reads::unchanged(&key, &old_source, &old_values, &dir, &source, &values)
            };
            if same_inputs && source == repo.join(old_source.strip_prefix(tree).map_err(Error::other)?) {
                continue;
            }
        }
        units.insert(dir.into_string());
    }
    Ok(StackChanges {
        files: changed,
        units,
    })
}

// Absolute paths returned by HCL directory helpers depend on the checkout.
fn relocate(value: &mut Value, from: &Utf8Path, to: &Utf8Path) {
    match value {
        Value::String(s) => {
            if let Some(suffix) = s.strip_prefix(from.as_str())
                && (suffix.is_empty() || suffix.starts_with('/'))
            {
                *s = format!("{to}{suffix}");
            }
        }
        Value::Object(object) => object.values_mut().for_each(|v| relocate(v, from, to)),
        Value::Array(items) => items.iter_mut().for_each(|v| relocate(v, from, to)),
        _ => {}
    }
}
