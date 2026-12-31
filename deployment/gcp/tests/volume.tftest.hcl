mock_provider "google" {
  mock_data "google_compute_disk" {
    defaults = { id = "projects/test-project/zones/europe-west1-b/disks/database" }
  }
}

variables {
  project        = "test-project"
  zone           = "europe-west1-b"
  name           = "test-database"
  machine_type   = "e2-standard-2"
  image          = "projects/ubuntu-os-cloud/global/images/family/ubuntu-2404-lts-amd64"
  subnetwork     = "projects/test-project/regions/europe-west1/subnetworks/private"
  data_disk_name = "database"
  release = {
    url             = "https://artifacts.example/krustdb.tar.gz"
    sha256          = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    filesystem_uuid = "bf619a4d-b021-4463-99ca-a08ca1ce23bf"
  }
}

run "single_writer" {
  command = plan
  assert {
    condition     = length(google_compute_instance.database.network_interface[0].access_config) == 0 && google_compute_attached_disk.data.mode == "READ_WRITE"
    error_message = "Use private-only networking and a dedicated writable data disk."
  }
  assert {
    condition     = startswith(google_compute_instance.database.metadata["user-data"], "#cloud-config\n")
    error_message = "Ubuntu must receive a cloud-init configuration."
  }
}
