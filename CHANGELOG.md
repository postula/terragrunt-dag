# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.11.0]

### Added

- `plan --capture-inputs` checks rendered Terragrunt inputs against the saved
  plan and writes their digest and the plan checksum to a private `inputs.json`.
- `apply-plans` rechecks inputs after prerequisites succeed. Changed or unreadable
  inputs produce `replan_required` in the journal. The report counts the unit
  as blocked. Unaffected branches can finish.

### Changed

- **Breaking for dependent bundles.** Regenerate dependent plans with
  `--capture-inputs` and keep `inputs.json` beside each dependent `plan.bin`
  until `seal-plans` creates a v2 manifest. Review the new digest before applying.
  Independent bundles continue to use v1.

[0.11.0]: https://github.com/postula/terragrunt-dag/releases/tag/v0.11.0

## [0.10.0]

### Added

- `plan` runs the units of one matrix entry and prints sanitized rows for
  `report`. It reads OpenTofu's JSON plan, continues after a failed unit and
  reports units skipped by a Terragrunt `exclude` block as `skipped`. Imports,
  moves and forgotten resources count as changes. `plan.bin` and `plan.txt` go to
  a private bundle that `seal-plans` can read. `for_each` keys are redacted unless
  `--show-instance-keys` is set.
- `report` accepts several JSON documents on stdin. `--expected-from` checks the
  results against the exact units of the discovery matrix and returns the merged
  rows. Rows accept `import` and `forget` counts and the `skipped` status.
- `verify-plans` runs the checks of `apply-plans` and prints the manifest without
  claiming or running the plans.
- `--exclude` drops units after change detection, and `--filter` can be repeated.
- `--flat` and `--max-jobs` pack units across layers for plan-only workflows.
- `--gha-empty-entry` emits a `skip` placeholder when no unit is selected.
- Matrix entries carry a readable `label`.
- A Nix flake builds the CLI for Linux and macOS.

### Changed

- The README and example workflow plan a tree with one matrix instead of one job
  per layer. Layers are only needed to apply.
- `report` describes a change without resource counts as `outputs or moves only`.
- `OutputConfig` has new public fields. Library callers that build it field by
  field need `..Default::default()`.

[0.10.0]: https://github.com/postula/terragrunt-dag/releases/tag/v0.10.0

## [0.9.1]

### Fixed

- Nested stack discovery no longer emits an extra parent unit when the
  filesystem returns a generated child stack before its parent.
- Release builds use the tagged Rust toolchain and lockfile, matching CI.
  Removed the duplicate homepage that caused Cargo 1.101 to reject builds
  with warnings denied.
- Development and release builds now use Rust 1.101.0. CI also runs the
  test suite on the minimum supported Rust version, 1.91.1.

[0.9.1]: https://github.com/postula/terragrunt-dag/releases/tag/v0.9.1

## [0.9.0]

### Added

- `--generated-values` reads literal values from a freshly generated local
  stack. `--generated-base` compares two generated checkouts at HEAD and the
  Git merge base without executing stack commands.
- Change detection follows local files and directories outside the scan
  directory, including Helm charts, templates, policies and scripts. It
  recognizes Terraform and Terragrunt file functions and explicit read markers.
- `--compare-stack-values` with `--format gha --base-ref` compares generated
  units with the merge base by source and the evaluated keys each unit reads.
  Uncertain reads retain broader comparison. File watches and dependency
  cascading still apply ([#65](https://github.com/postula/terragrunt-dag/issues/65)).
- `seal-plans` creates a manifest and review digest for saved Terragrunt plans.
  It records the source revision, tree, deployment target, expiry, unit
  dependencies and SHA-256 checksums.
- `apply-plans` verifies the entire bundle before claiming it once and running
  the reviewed plans in dependency order. Failures block dependent units.
  The claim journal records outcomes for recovery. Consumers must share an
  atomic claim store and obtain the approved digest from a trusted source.
- `report` renders sanitized plan results or an apply journal as a JSON
  summary and ordered Markdown pages. It groups changes by environment,
  lists failures and destructive changes first, and collapses unchanged units.

### Fixed

- Preserve independent dependency paths when runtime inputs are unavailable.
  Resolve computed dependency lists, `compact`, local lookups and interpolated
  relative paths. Repeated literal object keys retain their last value.
- Reject incomplete stacks in matrix generation and missing dependency paths
  in strict scans and saved-plan promotion. The example workflow passes
  matrix fields to the shell as data.

### Changed

- Updated Rust dependencies, including `hcl-rs` 0.20.4, `walkdir` 3.1.1 and
  `rstest` 0.29.1, while retaining Rust 1.91.1 support. Library callers
  passing HCL types to the public API need the corresponding `hcl-rs` version.
- Switched YAML serialization to `yaml_serde` to remove the unmaintained
  `unsafe-libyaml` dependency ([RUSTSEC-2024-0449](https://rustsec.org/advisories/RUSTSEC-2024-0449.html)).
  For library callers, `Output::to_yaml` and `OutputError::YamlError` now
  expose `yaml_serde::Error`.
- The new subcommand names are reserved. To scan a directory named `report`,
  `seal-plans` or `apply-plans`, prefix its name with `./`.

[0.9.0]: https://github.com/postula/terragrunt-dag/releases/tag/v0.9.0

## [0.8.0] - 2026-08-24

### Added

- `--max-units-per-layer <N>` (default `256`) for `--format gha`. GitHub Actions
  caps a matrix at 256 jobs per workflow run, so a layer wider than that emitted
  a matrix the consumer could not expand and there was no knob to trade
  parallelism for width. Layers wider than `N` are now split into `ceil(n/N)`
  consecutive layers and every layer above is shifted up. Units sharing a layer
  are mutually independent by construction, so splitting one preserves every
  edge; chunking is by sorted unit name so a unit keeps its cell across reruns.
  `0` disables splitting. ([#67])

  `--max-layers` is now measured against the post-split depth, and reports
  `MaxLayersExceededAfterSplit` when splitting is what pushed the DAG over the
  cap, so the consumer knows whether to add layer jobs or raise
  `--max-units-per-layer`. A DAG that fit `--max-layers` before this release may
  now exceed it.

- `--units-per-job <K>` (default `1`) for `--format gha`, packing K units into
  one matrix cell. Units sharing a layer are mutually independent, so one job
  can run several back to back; this narrows a wide layer without adding depth,
  which splitting cannot do. On the 913-unit tree with profile
  `[414, 238, 83, 67, 42, 40, 22, 7]`, splitting alone at a cap of 100 costs six
  extra layers (8 to 14), while `--units-per-job 5` gets under the same cap at
  the original depth of 8, with 186 cells instead of 913.

  Batching is applied before splitting, and `--max-units-per-layer` now counts
  matrix cells rather than raw units. At the default `--units-per-job 1` a cell
  is a unit, so the two are the same number and nothing changes.

  At `K > 1` the entry shape changes: a cell no longer maps to one unit, so
  `working-directory` and `dependencies` are replaced by a `units` list and
  `name` becomes a job label. The shape follows the flag rather than the cell,
  so a matrix never mixes both forms. At the default `K = 1` the entry shape is
  untouched.

### Changed

- `--format gha` now orders the `include` array by layer, then unit name.
  Entry contents are unchanged; only their position in the array moves.
  Previously the order followed discovery, which interleaved layers and varied
  with the filesystem. Consumers that slice the matrix by `layer` are
  unaffected; one relying on the array's previous order is not.

- `thiserror` to 2.0.20. ([#69])

[#67]: https://github.com/postula/terragrunt-dag/issues/67
[#69]: https://github.com/postula/terragrunt-dag/pull/69
[0.8.0]: https://github.com/postula/terragrunt-dag/releases/tag/v0.8.0

## [0.7.4] - 2026-07-29

### Fixed

- Units reached through a `stack` block now watch every stack file on the path
  to them, not just the innermost one. `build_synthetic_project` recorded a
  single `stack_file`, and the recursion into a sourced stack replaced it with
  the child, so ancestors were dropped. ([#63])

  The consequence lands hardest on the layout a monorepo converges on: a root
  `terragrunt.stack.hcl` that declares nothing but `stack` blocks, passing
  shared configuration down through `values`. Every unit then watched some
  `stacks/<x>/terragrunt.stack.hcl` and none watched the root, so the file
  defining the inputs for the entire tree was watched by no unit at all. Under
  `--gha-filter-unchanged` a diff confined to it produced an empty matrix:
  consumers planned nothing and reported success. On the repository this
  surfaced on, a change to the root stack file matched 0 of 107 units.

  Expect more units than 0.7.3 retained, and note the new shape: because a
  root stack file legitimately parameterizes everything beneath it, editing one
  now flags every unit it reaches. That is a full-tree plan where there was
  previously an empty one. Scoping it more tightly would mean diffing each
  unit's evaluated `values` between the base and head commits, which this
  release does not attempt.

  Ancestry is per-path rather than accumulated globally, so sibling stacks
  expanded during the same run do not leak into each other's watch lists.
  Entries are canonicalized, matching what the recursion already passed for
  child stacks, so a caller using the library API with a relative root no
  longer contributes an unmatchable relative entry.

[#63]: https://github.com/postula/terragrunt-dag/issues/63
[0.7.4]: https://github.com/postula/terragrunt-dag/releases/tag/v0.7.4

## [0.7.3] - 2026-07-29

### Fixed

- Stack files instantiated more than once now expand for every instantiation.
  The guard that stops a leaf being emitted twice was keyed on
  `(source, unit.path)`, which sibling `stack` blocks sourcing one shared stack
  file share: the same `stacks/app/terragrunt.stack.hcl` referenced once per
  environment resolves to the same source and declares the same path each time.
  Only the first emitted its leaves. For the rest the recursion produced
  nothing, so the parent shell was kept and every unit beneath it was missing
  from the output. ([#61])

  Emitted entries could therefore be directories that still contain a nested
  `.terragrunt-stack/`. On the monorepo this surfaced on, 10 of 72 entries were
  such shells, hiding 35 leaf directories, and which instantiation expanded
  varied between runs on an identical tree. Consumers driving per-unit
  validate or plan from `--format gha` were silently skipping roughly a third
  of their units, with reruns covering a different subset.

  The guard is now keyed on the materialized unit directory, which is unique
  per instantiation. The original intent is preserved: a leaf reached through
  both discovery and recursion still dedups, because it resolves to one
  directory. Expect more units in the output than 0.7.2 produced.

[#61]: https://github.com/postula/terragrunt-dag/issues/61
[0.7.3]: https://github.com/postula/terragrunt-dag/releases/tag/v0.7.3

## [0.7.2] - 2026-07-29

### Fixed

- Change detection now matches glob watch patterns against changed paths.
  `unit_is_changed` compared each watch entry using a directory prefix or exact
  string equality, and the directory test keys off a `.` in the last component.
  A pattern such as `modules/vpc/**/*.tf*` has last component `*.tf*`, so it was
  classed as an exact file path and compared with `==` against a concrete path,
  which never holds. Glob watch entries therefore matched nothing.

  The failure was silent and partial. Watch entries that are exact file paths
  still matched, so shared and stack-level edits were detected, while module
  sources — which are watched only via globs — were invisible. Under
  `--gha-filter-unchanged` a diff confined to module code produced an empty
  matrix, so consumers validated nothing and reported success. Anyone relying
  on that flag should expect more units to be retained now, which is the
  intended behaviour rather than a regression. ([#59])

  `**` matches zero intermediate directories, so `modules/x/**/*.tf*` matches
  both `modules/x/variables.tf` and `modules/x/sub/main.tf`. A pattern the glob
  parser rejects is treated as a literal path rather than matching everything.

[#59]: https://github.com/postula/terragrunt-dag/issues/59
[0.7.2]: https://github.com/postula/terragrunt-dag/releases/tag/v0.7.2

## [0.7.1] - 2026-07-29

### Fixed

- `--gha-filter-unchanged` now assigns layers after filtering rather than
  before, so the emitted layers are dense from 0. Units that survived the
  filter previously kept their index from the unfiltered DAG, leaving gaps: a
  changed sink stayed at its original layer with nothing below it. Consumers
  that sequence jobs by layer waited on layers that had no work, and
  `--max-layers` was measured against the unfiltered depth, so a single
  changed layer-3 unit reported four buckets and could trip a cap even though
  the real work was one layer deep. Layer numbers in filtered output change,
  and dependencies on filtered-out units are ignored when layering, which is
  the rule already applied to dependency paths that match no emitted unit.
  ([#57])

  Note for consumers with a fixed number of layer jobs: this makes empty
  layers a suffix rather than scattered holes, but does not remove them. A
  diff touching no unit still yields an empty result, as do layers beyond the
  filtered depth. On runners that drop rather than skip a job whose matrix is
  empty, such a layer can break a `needs:` chain.

[#57]: https://github.com/postula/terragrunt-dag/issues/57
[0.7.1]: https://github.com/postula/terragrunt-dag/releases/tag/v0.7.1

## [0.7.0] - 2026-07-28

### Fixed

- Units from a `stack` block whose source lives elsewhere in the repo are now
  materialized under the parent unit's `.terragrunt-stack/` tree instead of
  under the sourced tree. Recursion previously derived the unit path from the
  child stack file's own directory, so with root `live` a stack sourcing
  `stacks/vault` emitted units at `stacks/vault/.terragrunt-stack/*` — outside
  the requested root. Emitted paths change for these units, and they now stay
  within the root by construction. ([#48])
- Dependency targets for a stack unit resolve from where the unit
  materializes rather than from the shared module directory. Before
  `terragrunt stack generate` had run, a unit's `../backends` resolved to
  `modules/vault/auth/backends` instead of the sibling unit, leaving no edge
  between any two emitted units. Config is still read from the module, the
  only place it exists pre-generation. ([#48])
- Together these produced a matrix in which every unit was reported as
  layer 0 while still declaring dependencies. Consumers that treat the layer
  as an execution barrier ran dependents concurrently with their
  dependencies, so a green run carried no ordering guarantee. ([#48])

### Added

- Dependencies that match no emitted unit are reported instead of being
  silently dropped during layering. A graph in which no edge links two
  emitted units warns by default and fails under `--strict`. It is a warning
  rather than a hard error because `--filter` and `--gha-filter-unchanged`
  legitimately drop dependency targets. ([#48])
- `--verbose` now lists the generated projects on stderr with each unit's
  layer and the dependencies it waits on, so tools that consume stdout
  (Atlantis pre-workflow hooks, CI matrix steps) can see what was generated.
  ([#19])

### Security

- `crossbeam-epoch` 0.9.20 resolves [RUSTSEC-2026-0204]: the `fmt::Pointer`
  impl for `Atomic` and `Shared` dereferenced the underlying pointer, faulting
  on null. Reached transitively through `rayon`.

### Dependencies

- Bumped `camino`, `clap`, `glob`, `hcl-rs`, `rayon`, `serde`, `serde_json`
  and `thiserror`.
- Bumped `actions/checkout` to v7.0.1, `actions-rust-lang/setup-rust-toolchain`
  to v1.17.0, `softprops/action-gh-release` to v3.0.2 and
  `EmbarkStudios/cargo-deny-action` to v2.1.1.
- CI now passes `--locked`, so a `Cargo.lock` that no longer satisfies
  `Cargo.toml` fails the build instead of being silently regenerated.

[#19]: https://github.com/postula/terragrunt-dag/issues/19
[#48]: https://github.com/postula/terragrunt-dag/issues/48
[RUSTSEC-2026-0204]: https://rustsec.org/advisories/RUSTSEC-2026-0204
[0.7.0]: https://github.com/postula/terragrunt-dag/releases/tag/v0.7.0

## [0.6.0] - 2026-05-31

### Added

- `PathExpr::HclExpr` carries unresolved HCL expressions for lazy evaluation.
- `get_repo_root()`, `get_terragrunt_dir()`, and `get_parent_terragrunt_dir()`
  now return real paths instead of empty strings when called from `locals { }`
  or `values = ...` expressions in stack files.
- New `EvalReport` struct aggregates `values_failures`,
  `source_path_failures`, and `file_io_failures` collected during stack
  expansion.
- `--strict` (already existed) now escalates source-path eval failures and
  file-IO stub calls to errors, not just unresolved values.
- Stack `source` references in a parent stack file are now recursively
  followed: `stack "x" { source = "..." }` blocks parse the source's
  `terragrunt.stack.hcl` and emit the inner unit declarations as leaf
  entries. Parent `values = {...}` are bound as `values.X` in the recursed
  scope. Cycle detection and a configurable max recursion depth (default 32)
  prevent infinite loops. Remote stack sources (`git::`, `tfr://`, etc.) are
  skipped with a warning. Output shift: stacks no longer appear in output as
  shell entries; their leaf units do. This is the change that lets
  terragrunt-dag run against a stack-using repo without
  `terragrunt stack generate` first.

### Changed

- `--format gha` (and the other formats) now emit synthetic stack-expanded
  units whose `source` references `${local.x}` or `${values.x}`. Previously
  these units were silently skipped, requiring `terragrunt stack generate` to
  materialize them on disk first. Behavior change: a unit that depended on a
  `local.x`-interpolated source path now appears in output with its
  dependency edges, where it was previously missing.
- `file()`, `read_terragrunt_config()`, `templatefile()`, `jsondecode()`,
  `yamldecode()`, `find_in_parent_folders()`, `get_env()`, `run_cmd()`, and
  similar I/O-style functions are NOT implemented. Calls to them record
  `file_io_failures` and return empty values (or error under `--strict`).
  Real implementations are scheduled for a future release.

[0.6.0]: https://github.com/postula/terragrunt-dag/releases/tag/v0.6.0

## [0.5.0] - 2026-05-29

### Changed

- `--format atlantis` and `--format digger`: each project's `when_modified` /
  `include_patterns` list no longer contains the transitive watch files of its
  dependencies. Per-project file lists will be smaller. Cross-unit triggering
  still fires through Atlantis `depends_on` / `execution_order_group` and the
  Digger equivalent, so consumers relying on the old transitive lists should
  verify their dep edges still cover the trigger paths they expect (typically
  yes).
- `--cascade-dependencies` now actually controls dependency-edge propagation
  on the change-detection path. It was previously a no-op for the changed-set
  computation used by `gha` output and `--gha-filter-unchanged`. Users running
  with `--no-cascade-dependencies` will see a smaller matrix than before,
  containing only directly-changed units.

### Fixed

- Change detection no longer over-flags units. Previously a change to a single
  shared include such as `live/terragrunt.stack.hcl` marked every transitively
  dependent unit as changed, because each unit's `watch_files` set inherited
  the union of all its dependencies' watch files. Now only units whose own
  source files changed are seeded as changed, and the changed-set is
  propagated downstream through DAG edges (gated by `--cascade-dependencies`,
  default on).

[0.5.0]: https://github.com/postula/terragrunt-dag/releases/tag/v0.5.0
