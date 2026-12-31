# Single-writer KrustDB on EC2

Use an existing private subnet, security group, EC2 key pair and detached EBS volume in the same availability zone. Prepare a dedicated ext4 filesystem and record its filesystem UUID. Select an Ubuntu 24.04 AMI and a KrustDB Linux package built for its CPU. The VM needs outbound HTTPS access to the package and private SSH access from your admin network.

Place your values in `terraform.tfvars` in this directory.

```hcl
region             = "eu-west-1"
name               = "krustdb"
ami_id             = "<Ubuntu 24.04 AMI ID>"
instance_type      = "t4g.medium"
subnet_id          = "<private subnet ID>"
security_group_ids = ["<private administration security group ID>"]
ssh_key_name       = "<existing EC2 key pair>"
data_volume_id     = "<existing EBS volume ID>"
release = {
  url             = "https://artifacts.example/krustdb-v0.1.0-aarch64-unknown-linux-gnu.tar.gz"
  sha256          = "<64 hexadecimal digits>"
  filesystem_uuid = "<ext4 filesystem UUID>"
}
```

Run `terraform init`, `terraform plan -out=deploy.plan` and `terraform apply deploy.plan` with your usual AWS credentials. Use the private IP output through your VPN or bastion. On the guest run `sudo cloud-init status --wait`, `findmnt -M /var/lib/krustdb` and `systemctl status krustdb`. Forward the default IPC port with `ssh -L 5010:127.0.0.1:5010 ubuntu@PRIVATE_IP`.

The instance uses IMDSv2 and has no public IP. Keep credentials and signed URLs out of user data and Terraform state. Replacing the instance stops the previous writer before detaching the data volume. Terraform manages the VM and attachment. The data volume is independently owned and survives VM destruction. Use the live backup command before replacement and test reopening it on a separate filesystem.

See the [EBS attachment requirements](https://docs.aws.amazon.com/ebs/latest/userguide/ebs-attaching-volume.html) and [EC2 user data](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/user-data.html).
