$ErrorActionPreference = 'Stop'

# The Release workflow replaces the URL and checksum with the release's Windows archive.
# Chocolatey puts a shim for plugctl.exe on PATH.
$packageArgs = @{
  packageName    = $env:ChocolateyPackageName
  unzipLocation  = Split-Path -Parent $MyInvocation.MyCommand.Definition
  url64bit       = '__URL64__'
  checksum64     = '__CHECKSUM64__'
  checksumType64 = 'sha256'
}
Install-ChocolateyZipPackage @packageArgs
