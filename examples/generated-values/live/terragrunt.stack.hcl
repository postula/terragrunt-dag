locals {
  data = jsondecode(file("${get_repo_root()}/runtime.json"))
}

stack "group" {
  source = "${get_repo_root()}/stacks/group"
  path   = "group"
  values = { data = local.data }
}
