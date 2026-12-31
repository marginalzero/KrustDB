terraform {
  required_version = ">= 1.6, < 2.0"
}

variable "package_url" {
  type        = string
  description = "HTTPS URL of the native Linux KrustDB package for the VM architecture."
  validation {
    condition     = can(regex("^https://[^[:space:]]+$", var.package_url))
    error_message = "Use an HTTPS package URL reachable from the VM."
  }
}

variable "package_sha256" {
  type = string
  validation {
    condition     = can(regex("^[0-9a-fA-F]{64}$", var.package_sha256))
    error_message = "Provide the SHA-256 digest of the package."
  }
}

variable "filesystem_uuid" {
  type        = string
  description = "UUID of the existing ext4 filesystem on the dedicated data disk."
  validation {
    condition     = can(regex("^[0-9a-fA-F]{8}-([0-9a-fA-F]{4}-){3}[0-9a-fA-F]{12}$", var.filesystem_uuid))
    error_message = "Provide an ext4 filesystem UUID."
  }
}

output "user_data" {
  value = join("\n", ["#cloud-config", yamlencode({
    write_files = [{
      path        = "/usr/local/sbin/krustdb-install-volume"
      permissions = "0755"
      content     = file("${path.module}/install.sh")
    }]
    runcmd = [[
      "/usr/local/sbin/krustdb-install-volume", var.package_url,
      lower(var.package_sha256), lower(var.filesystem_uuid)
    ]]
  })])
}
