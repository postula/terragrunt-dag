unit "store" {
  path   = "store"
  source = "${get_repo_root()}/modules/store"
  values = { directory = get_repo_root() }
}

unit "app" {
  path   = "app"
  source = "${get_repo_root()}/modules/app"
  values = {
    name  = values.data.name
    links = { db = "store" }
  }
}

unit "other" {
  path   = "other"
  source = "${get_repo_root()}/modules/other"
}
