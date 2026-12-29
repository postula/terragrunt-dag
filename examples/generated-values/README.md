# Compare two generated stacks

The [root stack](live/terragrunt.stack.hcl) reads a JSON file and passes its
contents to a [nested stack](stacks/group/terragrunt.stack.hcl). The
[app](modules/app/terragrunt.hcl) interpolates the store name into a dependency
path. An optional dependency is absent, so `compact` removes the empty string.

Run the example from the terragrunt-dag repository root.

```sh
cargo test --locked --test stack_changes generated_comparison_normalizes_roots_and_preserves_cascades
```

The test copies this folder into a temporary repository and clones it to a
second directory. It writes representative generated files in each checkout
without running Terragrunt. Both checkouts contain a file like this one at
`live/.terragrunt-stack/group/.terragrunt-stack/app/terragrunt.values.hcl`.

```hcl
name  = "before"
links = { db = "store" }
```

| Change | Selected units |
| --- | --- |
| Identical inputs in different checkout directories | None |
| Change the name in `runtime.json` and regenerate | app |
| Edit the store module alone | store, then app |

For CI, treat this folder as its own Git repository. Prepare both checkouts
using the [generated values instructions](../../README.md#using-generated-stack-values).
The CLI takes the root of the second checkout, including its Git metadata.

```sh
terragrunt-dag live --format gha --base-ref origin/main \
  --compare-stack-values --generated-base "$BASE_CHECKOUT" --gha-filter-unchanged
```
