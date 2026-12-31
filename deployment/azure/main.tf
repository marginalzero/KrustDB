terraform {
  required_version = ">= 1.6, < 2.0"
  required_providers {
    azurerm = {
      source  = "hashicorp/azurerm"
      version = "~> 4.0"
    }
  }
}

variable "subscription_id" { type = string }
variable "resource_group_name" { type = string }
variable "name" { type = string }
variable "location" { type = string }
variable "zone" { type = string }
variable "vm_size" { type = string }
variable "subnet_id" { type = string }
variable "ssh_public_key" { type = string }
variable "image" {
  type = object({ publisher = string, offer = string, sku = string, version = string })
}
variable "data_disk" {
  type = object({ resource_group_name = string, name = string })
}
variable "release" {
  type = object({ url = string, sha256 = string, filesystem_uuid = string })
}

provider "azurerm" {
  subscription_id                 = var.subscription_id
  resource_provider_registrations = "none"
  features {}
}

module "guest" {
  source          = "../cloud-init"
  package_url     = var.release.url
  package_sha256  = var.release.sha256
  filesystem_uuid = var.release.filesystem_uuid
}

data "azurerm_managed_disk" "data" {
  name                = var.data_disk.name
  resource_group_name = var.data_disk.resource_group_name
}

resource "azurerm_network_interface" "database" {
  name                = "${var.name}-nic"
  location            = var.location
  resource_group_name = var.resource_group_name
  ip_configuration {
    name                          = "private"
    subnet_id                     = var.subnet_id
    private_ip_address_allocation = "Dynamic"
  }
}

resource "azurerm_linux_virtual_machine" "database" {
  name                            = var.name
  resource_group_name             = var.resource_group_name
  location                        = var.location
  zone                            = var.zone
  size                            = var.vm_size
  admin_username                  = "dbadmin"
  disable_password_authentication = true
  network_interface_ids           = [azurerm_network_interface.database.id]
  custom_data                     = base64encode(module.guest.user_data)
  admin_ssh_key {
    username   = "dbadmin"
    public_key = var.ssh_public_key
  }
  os_disk {
    caching              = "ReadWrite"
    storage_account_type = "Premium_LRS"
  }
  source_image_reference {
    publisher = var.image.publisher
    offer     = var.image.offer
    sku       = var.image.sku
    version   = var.image.version
  }
  lifecycle {
    precondition {
      condition     = lower(data.azurerm_managed_disk.data.location) == lower(var.location)
      error_message = "Use a data disk in the VM's Azure region."
    }
    precondition {
      condition     = length(data.azurerm_managed_disk.data.zones) == 0 || contains(data.azurerm_managed_disk.data.zones, var.zone)
      error_message = "Place the VM in one of the disk's availability zones."
    }
  }
}

resource "azurerm_virtual_machine_data_disk_attachment" "data" {
  managed_disk_id    = data.azurerm_managed_disk.data.id
  virtual_machine_id = azurerm_linux_virtual_machine.database.id
  lun                = 0
  caching            = "None"
}

output "private_ip" { value = azurerm_network_interface.database.private_ip_address }
