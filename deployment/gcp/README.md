# Single-writer KrustDB on Compute Engine

Select a private subnet with access to the package URL and a detached, single-writer zonal Persistent Disk with a dedicated ext4 filesystem. Grant administrators OS Login and a private SSH route or IAP access. Select an Ubuntu 24.04 image that runs cloud-init and a Linux package for the VM's CPU.

Create `terraform.tfvars` in this directory.

```hcl
project        = "<GCP project ID>"
zone           = "europe-west1-b"
name           = "krustdb"
machine_type   = "e2-standard-2"
image          = "<Ubuntu 24.04 Compute Engine image self-link>"
subnetwork     = "<private subnet self-link>"
data_disk_name = "krustdb-data"
release = {
  url             = "https://artifacts.example/krustdb-v0.1.0-x86_64-unknown-linux-gnu.tar.gz"
  sha256          = "<64 hexadecimal digits>"
  filesystem_uuid = "<ext4 filesystem UUID>"
}
```

With Google Application Default Credentials configured, run `terraform init`, `terraform plan -out=deploy.plan` and `terraform apply deploy.plan`. Connect over your private route or run `gcloud compute ssh krustdb --zone=europe-west1-b --tunnel-through-iap -- -L 5010:127.0.0.1:5010` after configuring IAP firewall rules and permissions. On the guest run `sudo cloud-init status --wait`, `findmnt -M /var/lib/krustdb` and `systemctl status krustdb`.

This configuration creates a VM with a private network interface and manages its data-disk attachment. The data disk is independently owned. Changes to package or bootstrap settings replace the VM. Back up the log to a separate volume and stop the writer before releasing or replacing the node. Keep credentials and signed URLs out of metadata and Terraform state.

See [Compute Engine disk attachment](https://cloud.google.com/compute/docs/disks/attach-disks) and the [cloud-init GCE datasource](https://docs.cloud-init.io/en/latest/reference/datasources/gce.html).
