variable "subnets" {
  type = list(string)
}

resource "terraform_data" "app" {
  input = var.subnets
}
