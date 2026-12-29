# Watch files outside live/

Run these commands from the repository root. This example exercises change
detection only. It needs no providers, credentials or running cluster.

```sh
cargo run --locked --quiet -- examples/local-paths/live --format json
```

Look at `watch_files` for the three units.

- [web](live/web/terragrunt.hcl) sources a [Terraform module](modules/web/main.tf)
  that points to the local Helm chart through `path.module` and reads one JSON
  file through `file` and `path.root`.
- [checks](live/checks/terragrunt.hcl) depends on `web` and uses
  `mark_glob_as_read` for its own JSON files.
- [worker](live/worker/terragrunt.hcl) passes a directory through a nested
  Terragrunt input. Any file under that directory can change the unit.

## Replay the changes

This test copies the example into a temporary Git repository and checks each
edit independently. It leaves your checkout untouched.

```sh
cargo test --locked --test stack_changes local_paths_example_selects_only_consumers_and_dependents
```

| File edited or added | Direct consumers | With default dependency cascading |
| --- | --- | --- |
| `charts/web/templates/configmap.yaml` | web | web, checks |
| `policies/web.json` | web | web, checks |
| `policies/other.json` | none | none |
| `shared/checks/health.json` | checks | checks |
| `shared/checks/notes.txt` | none | none |
| `shared/worker/settings.yaml` | worker | worker |
| `shared/worker/nested/new.yaml` | worker | worker |

To inspect your own change after committing it, compare the latest commit
with its parent. Add `--cascade-dependencies=false` for direct consumers only.

```sh
cargo run --locked --quiet -- examples/local-paths/live --format gha \
  --base-ref HEAD^ --gha-filter-unchanged
```
