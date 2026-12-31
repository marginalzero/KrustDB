# Single-writer KrustDB on Azure

Select an existing resource group, private subnet and detached managed disk with a dedicated ext4 filesystem. Choose a single-attach disk. Check its state and share count with `az disk show -g GROUP -n NAME --query "[diskState,maxShares]"`. Match region and zone, and permit SSH from your admin network through its subnet security group. The guest needs outbound HTTPS access to its package URL. Use an Ubuntu 24.04 image, a compatible VM size and a matching Linux package.

Create `terraform.tfvars` in this directory.

```hcl
subscription_id     = "<subscription UUID>"
resource_group_name = "database-hosts"
name                = "krustdb"
location            = "westeurope"
zone                = "1"
vm_size             = "Standard_D2s_v5"
subnet_id           = "<existing private subnet resource ID>"
ssh_public_key      = "<OpenSSH public key>"
image               = { publisher = "Canonical", offer = "ubuntu-24_04-lts", sku = "server", version = "<available image version>" }
data_disk           = { resource_group_name = "database-volumes", name = "krustdb-data" }
release = {
  url             = "https://artifacts.example/krustdb-v0.1.0-x86_64-unknown-linux-gnu.tar.gz"
  sha256          = "<64 hexadecimal digits>"
  filesystem_uuid = "<ext4 filesystem UUID>"
}
```

With the Compute and Network providers registered and your Azure credentials configured, run `terraform init`, `terraform plan -out=deploy.plan` and `terraform apply deploy.plan`. From your private admin network connect to `dbadmin@PRIVATE_IP`. Run `sudo cloud-init status --wait`, `findmnt -M /var/lib/krustdb` and `systemctl status krustdb`. Reach IPC with `ssh -L 5010:127.0.0.1:5010 dbadmin@PRIVATE_IP`.

The managed disk is owned independently of this Terraform state. Quiesce and stop the writer before detaching its disk or destroying the VM. Back up the log to a separate volume first. Keep credentials and signed URLs out of custom data and Terraform state.

See [Azure managed data disk attachment](https://learn.microsoft.com/en-us/azure/virtual-machines/linux/attach-disk-portal) and [cloud-init in Azure](https://learn.microsoft.com/en-us/azure/virtual-machines/linux/using-cloud-init).
