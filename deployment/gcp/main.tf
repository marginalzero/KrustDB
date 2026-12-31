terraform {
  required_version = ">= 1.6, < 2.0"
  required_providers {
    google = {
      source  = "hashicorp/google"
      version = "~> 7.0"
    }
  }
}

variable "project" { type = string }
variable "zone" { type = string }
variable "name" { type = string }
variable "machine_type" { type = string }
variable "image" { type = string }
variable "subnetwork" { type = string }
variable "data_disk_name" { type = string }
variable "release" {
  type = object({ url = string, sha256 = string, filesystem_uuid = string })
}

provider "google" {
  project = var.project
  zone    = var.zone
}

module "guest" {
  source          = "../cloud-init"
  package_url     = var.release.url
  package_sha256  = var.release.sha256
  filesystem_uuid = var.release.filesystem_uuid
}

data "google_compute_disk" "data" {
  name = var.data_disk_name
  zone = var.zone
}

# cloud-init consumes user data once per instance. Replace the boot disk and
# guest when its installation instructions change, retaining the data disk.
resource "terraform_data" "bootstrap" {
  triggers_replace = sha256(module.guest.user_data)
}

resource "google_compute_instance" "database" {
  name         = var.name
  machine_type = var.machine_type
  zone         = var.zone

  boot_disk {
    auto_delete = true
    initialize_params { image = var.image }
  }
  network_interface { subnetwork = var.subnetwork }
  metadata = {
    user-data      = module.guest.user_data
    enable-oslogin = "TRUE"
  }

  lifecycle {
    ignore_changes       = [attached_disk]
    replace_triggered_by = [terraform_data.bootstrap]
  }
}

resource "google_compute_attached_disk" "data" {
  disk        = data.google_compute_disk.data.id
  instance    = google_compute_instance.database.id
  zone        = var.zone
  mode        = "READ_WRITE"
  device_name = "krustdb-data"
}

output "private_ip" { value = google_compute_instance.database.network_interface[0].network_ip }
