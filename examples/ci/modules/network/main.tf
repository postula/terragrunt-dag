resource "terraform_data" "subnet" {
  for_each = toset(["public", "private"])
  input    = each.key
}

output "subnets" {
  value = keys(terraform_data.subnet)
}
