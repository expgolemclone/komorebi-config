$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$config = Get-Content -Raw "$PSScriptRoot/../komorebi.json" | ConvertFrom-Json
$tag = ([uri]$config.'$schema').Segments[-2].TrimEnd('/')
$target = [IO.Path]::GetFullPath("$PSScriptRoot/../target/komorebi")
$patch = Join-Path (Get-ItemPropertyValue HKLM:/SOFTWARE/GitForWindows InstallPath) 'usr/bin/patch.exe'
$source = New-Item -ItemType Directory "C:/dev/tmp/komorebi-$([guid]::NewGuid())"

Push-Location $source
try {
    Invoke-WebRequest "https://codeload.github.com/LGUG2Z/komorebi/tar.gz/refs/tags/$tag" -OutFile source.tar.gz
    if ((Get-FileHash source.tar.gz).Hash -ne 'F15D3CCE344905BE88B7B3D714231EB985E0F5746C0CC79EA535951374A0F019') {
        throw "Unexpected komorebi source archive for $tag"
    }
    tar.exe -xzf source.tar.gz --strip-components 1
    & $patch -p1 --batch --forward --fuzz=0 --input "$PSScriptRoot/minimize.patch"
    cargo test --locked --release --target-dir $target -p komorebi --lib minimize_on_another_monitor
    cargo build --locked --release --target-dir $target -p komorebi --bin komorebi
} finally {
    Pop-Location
    Remove-Item -LiteralPath $source -Recurse -Force
}
