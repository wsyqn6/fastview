# 生成 winget 多文件清单（版本 / 安装器 / 语言）
# 用法：pwsh winget/generate.ps1 -Version 0.7.0 -InstallerPath target/release/FastView-Setup-0.7.0-x64.exe
param(
    [Parameter(Mandatory = $true)][string]$Version,
    [Parameter(Mandatory = $true)][string]$InstallerPath,
    [string]$OutputDir = "target/winget",
    [string]$Repository = "wsyqn6/fastview"
)

$ErrorActionPreference = "Stop"
$full = (Resolve-Path -LiteralPath $InstallerPath).Path
$fileName = Split-Path -Leaf $full
$sha = (Get-FileHash -LiteralPath $full -Algorithm SHA256).Hash.ToUpperInvariant()
$url = "https://github.com/$Repository/releases/download/v$Version/$fileName"
$id = "wsyqn6.FastView"
# Inno Setup 卸载键：{AppId}_is1，与 installer\FastView.iss 的 AppId 对齐
$productCode = "{B43C2F1E-9A7D-4E56-8C0B-6D2A9F4E7C13}_is1"
$manifestVersion = "1.10.0"

New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
$utf8 = [System.Text.UTF8Encoding]::new($false)

function Write-Manifest([string]$Name, [string]$Content) {
    $path = Join-Path $OutputDir $Name
    [System.IO.File]::WriteAllText($path, $Content.Replace("`r`n", "`n"), $utf8)
    Write-Host "wrote $path"
}

$versionYaml = @"
# yaml-language-server: `$schema=https://aka.ms/winget-manifest.version.$manifestVersion.schema.json
PackageIdentifier: $id
PackageVersion: $Version
DefaultLocale: en-US
ManifestType: version
ManifestVersion: $manifestVersion
"@

$installerYaml = @"
# yaml-language-server: `$schema=https://aka.ms/winget-manifest.installer.$manifestVersion.schema.json
PackageIdentifier: $id
PackageVersion: $Version
InstallerType: inno
Scope: user
InstallModes:
  - interactive
  - silent
  - silentWithProgress
InstallerSwitches:
  Silent: /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP-
  SilentWithProgress: /SILENT /SUPPRESSMSGBOXES /NORESTART /SP-
UpgradeBehavior: install
AppsAndFeaturesEntries:
  - DisplayName: FastView
    Publisher: FastView
    DisplayVersion: $Version
    ProductCode: '$productCode'
Installers:
  - Architecture: x64
    InstallerUrl: $url
    InstallerSha256: $sha
ManifestType: installer
ManifestVersion: $manifestVersion
"@

$enYaml = @"
# yaml-language-server: `$schema=https://aka.ms/winget-manifest.defaultLocale.$manifestVersion.schema.json
PackageIdentifier: $id
PackageVersion: $Version
PackageLocale: en-US
Publisher: wsyqn6
PublisherUrl: https://github.com/$Repository
PublisherSupportUrl: https://github.com/$Repository/issues
Author: FastView
PackageName: FastView
PackageUrl: https://github.com/$Repository
License: MIT
LicenseUrl: https://github.com/$Repository/blob/main/LICENSE
Copyright: Copyright (c) FastView Team
ShortDescription: A fast, lightweight, and modern image viewer for Windows.
Description: FastView is a minimalist Windows image viewer built with Rust and gpui. It uses WIC DCT scaling for a fast first frame, then fills in detail on demand, with a self-drawn titlebar and native backdrop materials.
Moniker: fastview
Tags:
  - image-viewer
  - photo
  - gif
  - rust
  - windows
ReleaseNotesUrl: https://github.com/$Repository/releases/tag/v$Version
ManifestType: defaultLocale
ManifestVersion: $manifestVersion
"@

$zhYaml = @"
# yaml-language-server: `$schema=https://aka.ms/winget-manifest.locale.$manifestVersion.schema.json
PackageIdentifier: $id
PackageVersion: $Version
PackageLocale: zh-CN
Publisher: wsyqn6
PublisherUrl: https://github.com/$Repository
PublisherSupportUrl: https://github.com/$Repository/issues
Author: FastView
PackageName: FastView
PackageUrl: https://github.com/$Repository
License: MIT
LicenseUrl: https://github.com/$Repository/blob/main/LICENSE
Copyright: Copyright (c) FastView Team
ShortDescription: 快速、轻量的 Windows 图片查看器。
Description: FastView 是基于 Rust 与 gpui 的极简 Windows 图片查看器。用 WIC DCT 缩放先出首帧，再按需补清晰，配合自绘标题栏与系统材质。
Tags:
  - image-viewer
  - photo
  - gif
  - rust
  - windows
ReleaseNotesUrl: https://github.com/$Repository/releases/tag/v$Version
ManifestType: locale
ManifestVersion: $manifestVersion
"@

Write-Manifest "$id.yaml" $versionYaml
Write-Manifest "$id.installer.yaml" $installerYaml
Write-Manifest "$id.locale.en-US.yaml" $enYaml
Write-Manifest "$id.locale.zh-CN.yaml" $zhYaml
