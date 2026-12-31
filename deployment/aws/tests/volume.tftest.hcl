mock_provider "aws" {
  mock_data "aws_subnet" {
    defaults = { availability_zone = "eu-west-1a" }
  }
  mock_data "aws_ebs_volume" {
    defaults = { availability_zone = "eu-west-1a", multi_attach_enabled = false }
  }
}

variables {
  region             = "eu-west-1"
  name               = "test-database"
  ami_id             = "ami-0123456789abcdef0"
  instance_type      = "t4g.medium"
  subnet_id          = "subnet-0123456789abcdef0"
  security_group_ids = ["sg-0123456789abcdef0"]
  ssh_key_name       = "test-key"
  data_volume_id     = "vol-0123456789abcdef0"
  release = {
    url             = "https://artifacts.example/krustdb.tar.gz"
    sha256          = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    filesystem_uuid = "bf619a4d-b021-4463-99ca-a08ca1ce23bf"
  }
}

run "single_writer" {
  command = plan
  assert {
    condition     = !aws_instance.database.associate_public_ip_address && aws_volume_attachment.data.stop_instance_before_detaching
    error_message = "The VM must be private and stop before its data disk is detached."
  }
}

run "refuse_mismatched_zone" {
  command = plan
  override_data {
    target = data.aws_ebs_volume.data
    values = { availability_zone = "eu-west-1b", multi_attach_enabled = false }
  }
  expect_failures = [aws_instance.database]
}
