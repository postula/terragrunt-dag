terraform {
  source = "../../modules/network"
}

exclude {
  if      = true
  actions = ["all"]
}
