locals {
  db = lookup(values.links, "db", "")
}

dependencies {
  paths = compact([try("../${local.db}", ""), try(values.optional_path, "")])
}

inputs = { label = "service-${values.name}" }
