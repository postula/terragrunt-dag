resource "helm_release" "web" {
  name   = "web"
  chart  = "${path.module}/../../charts/web"
  values = [file("${path.root}/../../policies/web.json")]
}
