# terragrunt-dag

[![crates.io](https://img.shields.io/crates/v/terragrunt-dag.svg)](https://crates.io/crates/terragrunt-dag) [![License: AGPL-3.0-or-later](https://img.shields.io/badge/license-AGPL--3.0--or--later-blue.svg)](LICENSE) [![CI](https://github.com/postula/terragrunt-dag/actions/workflows/ci.yml/badge.svg)](https://github.com/postula/terragrunt-dag/actions/workflows/ci.yml) [![docs.rs](https://docs.rs/terragrunt-dag/badge.svg)](https://docs.rs/terragrunt-dag) ![MSRV](https://img.shields.io/badge/rust-1.91.1%2B-blue.svg)

Fast dependency graph generator for terragrunt monorepos. Outputs Atlantis, Digger, GitHub Actions matrix, JSON, or YAML.

## Install

```bash
cargo install --path .
```

With Nix, use `nix run github:postula/terragrunt-dag` or the flake's `packages.<system>.default`.

## Usage

```bash
# Atlantis config
terragrunt-dag ./live/prod --format atlantis > atlantis.yaml

# Digger config
terragrunt-dag ./live/prod --format digger > digger.yaml

# GitHub Actions matrix (with change detection)
terragrunt-dag ./live/prod --format gha --base-ref origin/main > matrix.json

# JSON (for scripting)
terragrunt-dag ./live/prod --format json | jq '.projects[] | .name'
```

## Options

```
terragrunt-dag <ROOT> [OPTIONS]

Options:
  -f, --format <FORMAT>              Output format [json|yaml|atlantis|digger|gha] (default: json)
  -v, --verbose                      Debug output to stderr
      --filter <PATTERN>             Filter projects by glob (e.g., 'prod/*', '**/vpc'), repeatable
      --exclude <PATTERN>            Drop projects by glob once the graph is checked, repeatable
      --workflow <NAME>              Workflow name (default: terragrunt)
      --workspace <NAME>             Override workspace for all projects
      --autoplan                     Enable autoplan (default: true)
      --automerge                    Enable automerge (default: false)
      --parallel-apply               Enable parallel apply (default: false)
      --cascade-dependencies <BOOL>  Include transitive dependencies (default: true)
      --base-ref <REF>               Git ref to diff against for `gha` change detection (e.g., origin/main)
      --compare-stack-values         Compare evaluated stack inputs for `gha` with --base-ref
      --generated-values             Read fresh terragrunt.values.hcl files in the current checkout
      --generated-base <CHECKOUT>    Compare against a separately generated merge-base checkout
      --strict                       Reject cycles, evaluation failures and incomplete dependency graphs
      --gha-filter-unchanged         Drop unchanged units from the `gha` matrix (honors --cascade-dependencies)
      --max-layers <N>               For `gha`: fail non-zero if the DAG needs more than N layer buckets
      --max-units-per-layer <N>      For `gha`: split layers holding more than N matrix cells (default: 256, 0 disables)
      --units-per-job <K>            For `gha`: pack K units into one matrix cell (default: 1)
      --flat                         For `gha`: ignore layers, for plans only
      --max-jobs <N>                 For `--flat`: grow cells until at most N remain
      --gha-empty-entry              For `gha`: emit a `skip` placeholder when nothing is selected

Commands:
  plan          Plan one matrix entry and print sanitized rows
  report        Render rows or an apply journal as Markdown pages
  seal-plans    Seal saved plans and print the review digest
  verify-plans  Check an approved bundle without claiming it
  apply-plans   Claim and apply an approved bundle once
  cycles        Analyze dependency cycles
```

## What it does

1. Finds all `terragrunt.hcl` files
2. Parses `dependency`, `include`, `terraform.source`, `read_terragrunt_config()`, `file()`, `sops_decrypt_file()`
3. Resolves `find_in_parent_folders()`, `get_repo_root()`, path functions
4. Outputs projects with dependencies and watch files

## Output

Atlantis output includes `execution_order_group` for proper dependency ordering:

```yaml
projects:
- name: vpc
  dir: vpc
  workspace: vpc
  workflow: terragrunt
  autoplan:
    when_modified:
    - '**/*.hcl'
    - '**/*.tf'
    - ../../../root.hcl
    - ../../../_modules/vpc/**/*.tf
    enabled: true
  execution_order_group: 0
- name: app
  dir: app
  execution_order_group: 1  # runs after vpc
```

### GitHub Actions / Forgejo Actions matrix

The `gha` format emits a matrix object (`{"include":[...]}`) for `fromJSON()` in a downstream job. Each entry has a `name`, a readable `label` without the `.terragrunt-stack` directories, `working-directory`, `dependencies`, `layer` (= `execution_order_group`) and `changed`.

Plans read state without changing it, so they need no ordering. Use one flat matrix for a whole tree:

```yaml
jobs:
  discover:
    runs-on: ubuntu-latest
    outputs:
      matrix: ${{ steps.dag.outputs.matrix }}
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - id: dag
        run: |
          terragrunt-dag live --format gha --base-ref origin/main --gha-filter-unchanged \
            --flat --units-per-job 4 --max-jobs 200 --gha-empty-entry > matrix.json
          echo "matrix=$(cat matrix.json)" >> "$GITHUB_OUTPUT"

  plan:
    needs: discover
    runs-on: ubuntu-latest
    strategy:
      fail-fast: false
      matrix: ${{ fromJSON(needs.discover.outputs.matrix) }}
    steps:
      - uses: actions/checkout@v4
      - env:
          CELL: ${{ toJSON(matrix) }}
        run: terragrunt-dag plan live --cell "$CELL" --bundle "$RUNNER_TEMP/plans" > rows.json
```

[The example workflow](.github/workflows/example-gha-matrix.yml) runs this against [a small tree](examples/ci/README.md), then collects the rows into one report.

- `--filter` and `--exclude` can be repeated. A unit is kept when it matches any
  filter and no exclude. Excludes apply after change detection, so a change in an
  excluded unit still selects its dependents. `--strict` accepts dependencies on
  excluded units. Use excludes for units CI has no credentials for.
- `--flat` ignores layers and packs units across the whole selection. Cells hold
  `--units-per-job` units and grow until at most `--max-jobs` remain. With
  `--max-jobs`, entries always carry a `units` list. Flat entries leave out
  `dependencies`. Never use a flat matrix to apply.
- `--gha-empty-entry` adds `"skip":false` to every entry. When nothing is selected
  it emits one entry with `"skip":true` and `"excluded"`, the number of selected
  units that `--exclude` dropped. Runners that cannot expand an empty matrix get
  a job to run, and `plan` does nothing on it. Skip login steps with
  `if: ${{ !matrix.skip }}`.
- `--base-ref` requires `git` on PATH. By default a Git failure warns on stderr and
  marks all units unchanged.

To apply, order matters. Give each `layer` its own job, chain the jobs with
`needs:` and pass `--max-layers <N>` so that a DAG deeper than the workflow fails
instead of dropping units. [Saved plans](#promote-saved-plans) apply in dependency
order from a single job.

### Planning a matrix entry

`terragrunt-dag plan <ROOT> --cell <JSON> --bundle <DIR>` plans the units of one
matrix entry, in either shape. Paths are relative to the scan root, so generate
the matrix without `--base-dir`. [Generate stacks](https://docs.terragrunt.com/reference/cli/commands/stack/generate/)
first, with `terragrunt --working-dir <ROOT> stack generate`.

- **stdout** has one [report row](#render-ci-reports) per unit, with counts, resource
  addresses and output names. It never contains values. `for_each` keys become `[*]`
  unless you pass `--show-instance-keys`.
- **stderr** has Terragrunt's own log.
- **The bundle** has `<unit>/plan.bin`, in the layout `seal-plans` reads, and
  `<unit>/plan.txt`, the readable plan. Both can contain secrets. Keep them private
  or decide yourself what to publish.

A failed unit doesn't stop the others. The command prints every row, then exits
nonzero. A unit that Terragrunt leaves out, for example through an
[`exclude` block](https://docs.terragrunt.com/reference/hcl/blocks/exclude/), is
reported as `skipped` and doesn't fail the run. Plans that only import, move or
forget resources count as changes.

Set Terragrunt and OpenTofu options through their environment variables, such as
`TG_BACKEND_REQUIRE_BOOTSTRAP=true` or `TF_CLI_ARGS_plan=-lock=false`. This command
is tested with Terragrunt 1.2 and OpenTofu 1.13.

### Watching local files and directories

Try the [runnable local paths example](examples/local-paths/README.md) to see
which units a chart, policy or directory edit selects.

Scanning `live/` also picks up paths to other parts of the same Git repository.
For example, a unit sourcing `modules/web` can reference both a local Helm chart
and a policy file in its Terraform configuration.

```hcl
resource "helm_release" "web" {
  name  = "web"
  chart = "${path.module}/../../charts/web"
}

locals {
  policy = jsondecode(file("${path.root}/../../policies/web.json"))
}
```

Editing any file under `charts/web/` or the specific file `policies/web.json`
selects this unit and its dependents. Editing a sibling policy leaves it alone.
These watches work with or without `--compare-stack-values`.

- The CLI follows local Terraform child modules. It resolves static strings,
  [Terraform module paths](https://developer.hashicorp.com/terraform/language/expressions/references#filesystem-and-workspace-info),
  Terragrunt directory helpers such as `get_repo_root()` and `get_terragrunt_dir()`,
  and paths passed through stack values.
- A path-like string in a nested input or local can refer to an existing file
  or directory. The Git diff also supplies paths removed or renamed by a change.
  Directories are watched recursively. File extensions and `Chart.yaml` are optional.
- File arguments count even without a slash, including `file`, `filebase64`,
  `fileexists`, file hashes, `templatefile`, `read_terragrunt_config`,
  `read_tfvars_file` and `sops_decrypt_file`.
- [`fileset`](https://developer.hashicorp.com/terraform/language/functions/fileset)
  uses its directory and literal pattern. For an explicit dependency in Terragrunt,
  use [`mark_as_read`](https://docs.terragrunt.com/reference/hcl/functions/mark_as_read/)
  or [`mark_glob_as_read`](https://docs.terragrunt.com/reference/hcl/functions/mark_glob_as_read/).
  In a Terragrunt read marker, `config/**/*.yaml` requires a subdirectory.
  The same pattern in Terraform `fileset` includes files directly in `config/`.
  Brace alternatives broaden the watch to the enclosing directory.

Detection is static. The CLI does not download modules or run commands to
resolve paths. Remote sources and paths that depend on runtime values can
require an explicit watch.

### Comparing stack inputs

By default, editing a stack file selects every unit beneath it. To narrow that
selection, run from a clean checkout with enough history to find the merge base.

```sh
terragrunt-dag ./live --format gha --base-ref origin/main \
  --compare-stack-values --gha-filter-unchanged
```

The CLI expands the merge base in a temporary directory using a private Git
index. It matches generated units by repository-relative directory and selects
new units, units whose source changed and units whose **consumed inputs** changed.
Module files, includes, explicit watches and files inside a unit still count.
Dependents follow the usual cascade unless you pass `--cascade-dependencies=false`.

For example, two units can receive the same `services` map. If one reads
`values.services.api.size` and the other reads `values.services.web.size`,
changing only the API size selects the first unit directly. The CLI inspects
both revisions, including nested blocks, templates, literal string indexes,
literal `lookup` keys and statically resolved HCL includes. Reads in either
branch of a conditional count.

Passing a subtree such as `values.services` compares that entire subtree.
Dynamic indexing, forwarding all of `values`, reading `terragrunt.values.hcl`
or an unresolved include can require comparing the whole object for that
unit. A shared include that exports all values makes every recipient a reader.

The flag uses the built-in HCL evaluator. A missing merge base, tracked edits,
an unreadable base stack or an evaluation failure warns and selects all units.
If the CLI cannot enumerate HEAD, it exits with an error. `--strict` continues
to reject evaluation failures at HEAD. Omit the flag to avoid the extra checkout.

### Using generated stack values

When stack inputs depend on `run_cmd` or file reads, the static evaluator can
lack values. Ordinary scans retain independent object fields where possible.
For example, a literal dependency can still resolve when a sibling field
needs a runtime lookup. Strict scans and saved plans reject unresolved
dependency paths. A matrix scan stops if it cannot enumerate a stack.
Use `--strict` for JSON, YAML, Atlantis or Digger when a partial graph is
unacceptable. Their default remains best-effort with warnings. For graph
output, `--filter` can omit a known prerequisite. Strict mode still rejects
a target absent from discovery. Saved plans require all prerequisites in
the selected graph.

A dependency with `enabled = false` contributes no edge. The scanner can
also prove some conditions false using unit values, locals and literal locals
from repository-local HCL configuration reads. Unknown conditions retain
the edge. Runtime functions never run during discovery.

If CI already [generates the stack](https://docs.terragrunt.com/reference/cli/commands/stack/generate/),
use its resolved values. See the [nested example](examples/generated-values/README.md)
for a replay with two temporary checkouts.

```sh
# Graph and dependency order from the current generated tree
terragrunt-dag ./live --format gha --generated-values

# Compare with a separately generated checkout of the exact Git merge base
terragrunt-dag ./live --format gha --base-ref origin/main \
  --compare-stack-values --generated-base "$BASE_CHECKOUT" --gha-filter-unchanged
```

`--generated-base` implies `--generated-values` for HEAD. Supply the Git
checkout root, including its Git metadata, even when scanning a subdirectory.
The CLI checks the base commit and tracked edits in both trees. It compares
each leaf's complete generated values and module source, normalizing absolute
paths rooted in the other checkout. Explicit watches and cascading still apply.
An uncertain base selects every unit. Missing or invalid required HEAD values
stop the scan. Comparison never mixes generated and statically evaluated values.

**Caller responsibilities**

- Prepare fresh, isolated checkouts with trusted Git metadata and configuration.
  Generate both trees from their respective revisions with consistent tooling.
  Keep them read-only during the scan. Git cannot attest to the freshness of
  ignored generated files. Discard stale output before generation. Reusing an
  old tree can silently miss changes, including edits to files read through
  `run_cmd`. Stack file timestamps alone cannot detect those edits.
- Use this mode for local stack sources under the repository root with the
  standard `.terragrunt-stack` layout. Keep generated files private. For
  saved plans use the same mode and protect the checkout and generated
  configuration through review and application.
- Treat generation as code execution. Run it only in an appropriate trusted
  or isolated job. The scanner never invokes Terragrunt or `run_cmd` to
  resolve inputs. Generated values accept literal data only. Configuration
  can interpolate `"../${values.name}"`, while escaped `$${...}` in a value
  stays literal. Generated mode disables `get_env` during HCL evaluation.
- Treat matrix fields as data in downstream CI. Pass them through quoted
  environment variables instead of embedding expressions in shell scripts.

### Keeping a wide layer under the matrix cap

GitHub Actions [caps a matrix at 256 jobs per workflow run](https://docs.github.com/en/actions/reference/limits), so a layer wider than that produces a matrix the consumer cannot expand. For plans, `--flat --max-jobs` avoids layers altogether. This section covers layered workflows. Units within a layer are mutually independent, so there are two safe ways to narrow one, and they cost different things:

- `--units-per-job <K>` (default `1`) packs K units into one matrix cell. One job runs them back to back. Cell count drops, **depth does not change**.
- `--max-units-per-layer <N>` (default `256`) splits a layer holding more than N cells into `ceil(cells/N)` consecutive layers. This adds a barrier per split and charges the extra depth against `--max-layers`.

Batching is applied first, splitting to whatever is left over. Both chunk by sorted unit name, so a unit lands in the same cell across reruns; consumers keying caches or PR comments on position would otherwise see it move. `--max-layers` is measured after both.

The difference on a real 913-unit tree with layer profile `[414, 238, 83, 67, 42, 40, 22, 7]`:

| flags | depth | cells | widest layer |
|---|---|---|---|
| `--max-units-per-layer 0` (off) | 8 | 913 | 414 |
| `--max-units-per-layer 256` | 9 | 913 | 256 |
| `--max-units-per-layer 100` | 14 | 913 | 100 |
| `--max-units-per-layer 256 --units-per-job 2` | 8 | 458 | 207 |
| `--max-units-per-layer 100 --units-per-job 5` | 8 | 186 | 83 |

Splitting alone at a cap of 100 costs six extra layers; batching gets under the same cap at the original depth. Splitting is the backstop for what batching cannot absorb.

Because the documented cap is per *run* rather than per matrix, a workflow with several layer jobs may want a value below 256.

At `--units-per-job 1` each entry describes one unit, as above. Above 1 a cell no longer maps to a single unit, so `working-directory` and `dependencies` are replaced by a `units` list and `name` becomes a job label:

```json
{"name": "live_prod_vpc (+2 more)", "layer": 0, "changed": true,
 "units": [{"name": "live_prod_vpc", "working-directory": "live/prod/vpc", "dependencies": [], "changed": true}]}
```

The shape is decided by the flag, not per cell, so the matrix never has heterogeneous keys. A cell is `changed` if any unit in it is.

A unit is marked changed if any of its own source files changed, and (with `--cascade-dependencies`, the default) the change is propagated to its downstream dependents through the DAG.

## Promote saved plans

These opt-in commands replace CI code for manifest creation, checksum and expiry
checks, claiming an approval, ordering units and tracking partial failures.
Use the same root and optional `--filter` in both jobs. Include every resolved
dependency. Empty selections, cycles, project processing errors and unmaterialized
stack units are rejected. Check the discovered graph before approval. Static
discovery cannot evaluate every Terragrunt expression.

### Promoting units with dependencies

When a unit reads another unit's outputs through Terragrunt `inputs`, the
upstream apply can invalidate the saved downstream plan. For any cell with
dependent units, run the planner in the trusted checkout with input capture enabled.

```bash
terragrunt-dag plan live --cell "$CELL" --bundle "$BUNDLE" --capture-inputs
```

The planner runs [`terragrunt render --json`](https://docs.terragrunt.com/reference/cli/commands/render/)
before and after planning. Both renders must agree, and every rendered input
must match its [saved variable](https://opentofu.org/docs/internals/json-format/)
as JSON. A missing variable, type conversion or override can prevent capture.
Keep each unit's private `inputs.json` beside `plan.bin` until sealing. It binds
the plan checksum to the input digest. Keep these files in the same trusted
storage as the plan.

`seal-plans` requires capture for every unit with a discovered prerequisite.
Bundles with dependencies use manifest v2. Use the upgraded planner to regenerate
old dependent bundles and review their new digests. Independent bundles still
use v1. After sealing, only the manifest and plan binaries need to travel to
the apply job.

After a unit's prerequisites succeed, `apply-plans` renders its inputs again
immediately before execution. Changed or unreadable inputs produce
`replan_required` in the journal and count as blocked in the report. That unit
never starts, its descendants are blocked, and unaffected branches can finish.
The claim stays consumed. Reconcile completed changes, generate a fresh plan
and obtain approval for its new digest. CI controls who can approve that digest.

This check covers rendered `inputs` only. It cannot detect changes confined to
generated files, hooks or provider configuration. Use stable inputs, serialize
concurrent writers and keep credentials available for dependency reads.

### Example for one independent unit

Start with a clean, trusted checkout. Have the planning job write its binary
plan for `live/api` to `$BUNDLE/api/plan.bin`, as `terragrunt-dag plan` does, and
inspect it against deployment policy. Use a fresh private bundle directory outside
the checkout. Mirror each unit's root-relative path, placing a root unit's
`plan.bin` directly in the bundle.

```bash
terragrunt-dag seal-plans live --filter api --bundle "$BUNDLE" \
  --revision "$(git rev-parse HEAD)" --tree "$(git rev-parse 'HEAD^{tree}')" \
  --target "$ENVIRONMENT/live" --ttl-seconds "$PLAN_TTL_SECONDS"
```

Sealing creates `manifest.json` once and prints its SHA-256 digest. The manifest
binds the revision, tree, target, creation and expiration times (Unix seconds),
ordered units, dependencies and plan checksums. Publish the exact bundle to
encrypted, immutable storage. Bind the digest to the review through a trusted
channel separate from the downloaded artifacts.

In a separately authorized job, restore the bundle. Recheck the source run,
latest approval, checkout, target and policy. This example promotes the same
commit that produced the plan.

```bash
terragrunt-dag apply-plans live --filter api --bundle "$BUNDLE" \
  --revision "$(git rev-parse HEAD)" --tree "$(git rev-parse 'HEAD^{tree}')" \
  --target "$ENVIRONMENT/live" --digest "$APPROVED_DIGEST" --claims "$CLAIMS"
```

To inspect a downloaded bundle before claiming it, run `verify-plans` with the same
options except `--claims`. It makes the same checks and prints the manifest without
claiming or running anything. `apply-plans` repeats them.

For merges, independently verify that the reviewed source belongs to the current
merge and supply that source revision with the actual deployment tree. The CLI
compares caller-supplied identities. It cannot authenticate them or detect
uncommitted inputs. Keep authorization, credentials, plan inspection, source and
target policy, supersession, PR comments and status updates in CI. Pin trusted
binaries and control the checkout, hooks, temporary directory and environment.

### Claims and recovery

All consumers need the same pre-existing private, durable `--claims` directory
with atomic exclusive file creation. After verifying every plan the CLI creates
`<digest>.jsonl`. That journal is also the permanent claim, even when empty.
Isolated runner disks alone cannot prevent replay. With object storage, have CI
atomically create a shared claim keyed by the approved digest before starting
the command. Only the successful creator may proceed, once. Treat ambiguous
writes as consumed. Persist the local journal and recovery files securely even
when the job fails.

The CLI checks expiry before claiming and before each unit. It passes private
copies of the verified bytes to Terragrunt in DAG order with automatic retries
disabled. A failure blocks dependents while independent branches can finish.
Incomplete runs exit nonzero. Standard output and the journal contain JSON lines
with the unit, zero-based index and status. A final `running` means the outcome
is unknown.

Treat `<digest>.<index>.log` in the claims directory and any `errored.tfstate`
under unit directories or caches as sensitive. Secure them before runner cleanup.
Reconcile state and actual resources, then generate and review fresh plans.
Never delete a claim to retry or reseal stale plans.

## Render CI reports

`terragrunt-dag report` reads sanitized JSON on stdin, such as the output of
`terragrunt-dag plan`. Several documents can follow each other, one per job.
Pass the discovery matrix so that a missing or unexpected unit is named and
clears `ok`:

```bash
cat rows-*.json | terragrunt-dag report live --expected-from matrix.json
```

The result then also has `units`, the merged rows for further automation. It is
`null` when the units don't match the matrix exactly. Without a matrix file,
supply the expected number of units instead.

```bash
terragrunt-dag report --expected 2 <<'JSON'
{
  "units": [
    {"unit":"test/api","environment":"test","status":"changed","create":1,"destroy":1,"text":"Replace the API instance"},
    {"unit":"test/db","environment":"test","status":"unchanged"}
  ],
  "instructions":"Request a fresh review if this saved plan expires."
}
JSON
```

Use one row per unit with status `changed`, `unchanged`, `skipped` or `failed`. For
changes, `create`, `update`, `destroy`, `import` and `forget` default to zero. All
zeros means that only outputs or resource addresses change.
Count replacements as both create and destroy. Omit `environment` to use the
nearest `env.hcl` under the optional root argument, falling back to `Other`.
Only pass allowlisted public text. Fencing protects Markdown formatting and
doesn't redact secrets. Keep state, raw plans and private logs out of the input.
Optional plain-text `instructions` appear only in the summary of a complete,
failure-free plan with changes.

Feed the saved-plan journal directly to the same renderer after execution.
Use the reviewed manifest's unit count for `EXPECTED`.

```bash
terragrunt-dag report live --journal --expected "$EXPECTED" < "$CLAIMS/$APPROVED_DIGEST.jsonl"
```

A final `running` event counts as interrupted with unknown outcome. The command
returns JSON with `summary` for the job summary, `pages` in publication order
and `ok` for result checks. The summary already starts `pages[0]`. Rendering
can succeed with `ok: false` for missing, failed or unfinished work. Malformed
input and labels or instructions too large to fit cause a nonzero exit.

Replace the CI script's aggregation, sorting, Markdown and pagination with
this output. By default each page leaves 1,024 of 60,000 UTF-8 bytes for the
publisher. Set `--max-bytes` and `--reserve-bytes` to cover your largest header,
marker and navigation links. Check the final byte length after adding them.
CI still owns authorization, status updates, sticky comment IDs and links.
Publish continuation pages first, remove obsolete pages after a shorter
replan, then update the root comment only after those operations succeed.

## Performance

Target: <500ms for 800 projects. Uses rayon for parallel processing and caches parsed configs.

## Comparison with terragrunt-atlantis-config

| Feature                         | terragrunt-dag               | terragrunt-atlantis-config                       |
|---------------------------------|------------------------------|--------------------------------------------------|
| **Language**                    | Rust                         | Go                                               |
| **Output formats**              | Atlantis, Digger, JSON, YAML | Atlantis only                                    |
| **execution_order_group**       | Always computed              | Opt-in (`--execution-order-groups`)              |
| **Parallel processing**         | Yes (rayon)                  | No
| **Config caching**              | Yes                          | No                                               |
| **autoplan default**            | true                         | false                                            |
| **create-workspace default**    | Per-project name             | false (uses "default")                           |
| **Dependency cascade**          | Yes (`--cascade-dependencies`) | Yes (`--cascade-dependencies`)                 |
| **locals overrides**            | No                           | Yes (`atlantis_skip`, `atlantis_workflow`, etc.) |
| **extra_atlantis_dependencies** | No                           | Yes                                              |
| **Project markers**             | No                           | Yes (`--project-hcl-files`)                      |
| **Pre-workflow hook**           | Manual setup                 | Documented                                       |
| **preserve-workflows**          | No                           | Yes                                              |
| **apply-requirements**          | No                           | Yes                                              |

### When to use terragrunt-dag

- You need Digger or JSON/YAML output
- You want execution ordering by default
- You want fast builds (Rust binary, config caching)
- Simple setup without per-module overrides

### When to use terragrunt-atlantis-config

- You need per-module locals overrides (`atlantis_skip`, `atlantis_workflow`)
- You need `extra_atlantis_dependencies` for custom watch files
- You need `--apply-requirements` or `--preserve-workflows`

## License

GNU Affero General Public License v3.0 or later (AGPL-3.0-or-later). See [LICENSE](LICENSE) for the full text.
