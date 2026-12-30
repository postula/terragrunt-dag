# Plan a tree in CI without extra scripts

[The workflow](../../.github/workflows/example-gha-matrix.yml) runs these three
commands against this tree with real Terragrunt and OpenTofu. No unit needs a
provider or credentials.

```sh
cd examples/ci
terragrunt-dag live --format gha --flat --units-per-job 2 --max-jobs 200 \
  --gha-empty-entry --exclude manual > matrix.json

# Once per matrix entry
terragrunt-dag plan live --cell "$(jq -c '.include[0]' matrix.json)" \
  --bundle "$(mktemp -d)" > rows-0.json

cat rows-*.json | terragrunt-dag report live --expected-from matrix.json
```

- [app](live/app/terragrunt.hcl) depends on [network](live/network/terragrunt.hcl).
  Neither plan changes state, so they can share a job.
- [retired](live/retired/terragrunt.hcl) has an `exclude` block and is reported as `skipped`.
- [manual](live/manual/terragrunt.hcl) stands for a unit CI has no credentials for.
  `--exclude` leaves it out of the matrix.

The commands above plan the first entry only, so the report lists the units of
the second as missing and sets `ok` to `false`. Plan every entry to complete it.
