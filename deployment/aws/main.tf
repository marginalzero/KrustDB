terraform {
  required_version = ">= 1.6, < 2.0"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 6.0"
    }
  }
}

variable "region" { type = string }
variable "name" { type = string }
variable "ami_id" { type = string }
variable "instance_type" { type = string }
variable "subnet_id" { type = string }
variable "security_group_ids" { type = set(string) }
variable "ssh_key_name" { type = string }
variable "data_volume_id" { type = string }
variable "release" {
  type = object({ url = string, sha256 = string, filesystem_uuid = string })
}

provider "aws" { region = var.region }

module "guest" {
  source          = "../cloud-init"
  package_url     = var.release.url
  package_sha256  = var.release.sha256
  filesystem_uuid = var.release.filesystem_uuid
}

data "aws_subnet" "selected" { id = var.subnet_id }

data "aws_ebs_volume" "data" {
  filter {
    name   = "volume-id"
    values = [var.data_volume_id]
  }
}

resource "aws_instance" "database" {
  ami                         = var.ami_id
  instance_type               = var.instance_type
  subnet_id                   = var.subnet_id
  associate_public_ip_address = false
  vpc_security_group_ids      = var.security_group_ids
  key_name                    = var.ssh_key_name
  user_data_base64            = base64gzip(module.guest.user_data)
  user_data_replace_on_change = true

  metadata_options {
    http_tokens = "required"
  }

  root_block_device {
    encrypted = true
  }

  lifecycle {
    precondition {
      condition     = data.aws_subnet.selected.availability_zone == data.aws_ebs_volume.data.availability_zone
      error_message = "The existing EBS data volume and the VM subnet must be in the same availability zone."
    }
    precondition {
      condition     = !data.aws_ebs_volume.data.multi_attach_enabled
      error_message = "Use an EBS volume with Multi-Attach disabled for the database writer."
    }
  }
  tags = { Name = var.name }
}

resource "aws_volume_attachment" "data" {
  device_name                    = "/dev/sdf"
  volume_id                      = var.data_volume_id
  instance_id                    = aws_instance.database.id
  force_detach                   = false
  stop_instance_before_detaching = true
}

output "instance_id" { value = aws_instance.database.id }
output "private_ip" { value = aws_instance.database.private_ip }
