terraform {
  source = "."
}

inputs = {
  config = {
    directory = "${get_terragrunt_dir()}/../../shared/worker"
  }
}
