terraform {
  source = "."
}

dependencies {
  paths = ["../web"]
}

locals {
  checks = mark_glob_as_read("../../shared/checks/*.json")
}
