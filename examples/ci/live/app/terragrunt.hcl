terraform {
  source = "../../modules/app"
}

dependency "network" {
  config_path = "../network"

  mock_outputs = {
    subnets = ["mock"]
  }
}

inputs = {
  subnets = dependency.network.outputs.subnets
}
