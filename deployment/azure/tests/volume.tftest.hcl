mock_provider "azurerm" {
  mock_data "azurerm_managed_disk" {
    defaults = {
      id       = "/subscriptions/00000000-0000-0000-0000-000000000001/resourceGroups/data/providers/Microsoft.Compute/disks/database"
      location = "westeurope"
      zones    = ["1"]
    }
  }
}

variables {
  subscription_id     = "00000000-0000-0000-0000-000000000001"
  resource_group_name = "hosts"
  name                = "test-database"
  location            = "westeurope"
  zone                = "1"
  vm_size             = "Standard_D2s_v5"
  subnet_id           = "/subscriptions/00000000-0000-0000-0000-000000000001/resourceGroups/network/providers/Microsoft.Network/virtualNetworks/private/subnets/admin"
  ssh_public_key      = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQC/ZfltyXaRAeuHIwirIfRQpGrsoC2+O1YKnkaUp2qKqfLsy+7t/IEXlFO1Vn0kkqM4is7Os0vXoaznBqR21RthMdk1zDus9vz6Jn8LvTjulbMjArjHz7ETweO70kFxUk6bAKdt+XuSi+VyPeJcRv5Wyef7uk5ivtVuwP/Yl9HP2DzfEQsVfiIGrwnJXXNDSwcGIGX8X53OXENcaxBDZw9B8XbsGknUpvW2Is25RVSAA/H5qjj2ChwF9u//r4IiZSfH+CG7oF0mhlecAi/M8hIRJo6n59iHRoJhAGf5FZbHY58/Hc55yo1MrrKZKkuUMNGyfTPNmjtHa3BGYsTxrUzn terraform-mock-test"
  image               = { publisher = "Canonical", offer = "ubuntu-24_04-lts", sku = "server", version = "latest" }
  data_disk           = { resource_group_name = "data", name = "database" }
  release = {
    url             = "https://artifacts.example/krustdb.tar.gz"
    sha256          = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    filesystem_uuid = "bf619a4d-b021-4463-99ca-a08ca1ce23bf"
  }
}

run "single_writer" {
  command = plan
  assert {
    condition     = azurerm_linux_virtual_machine.database.disable_password_authentication && azurerm_virtual_machine_data_disk_attachment.data.caching == "None"
    error_message = "Use key-only login and uncached data-disk writes."
  }
}
run "refuse_mismatched_zone" {
  command = plan
  variables { zone = "2" }
  expect_failures = [azurerm_linux_virtual_machine.database]
}
