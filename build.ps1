# Собирает dist/jarvis-plugin-arm64.zip и dist/jarvis-plugin-armv7.zip. Нужен только Rust.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $PSScriptRoot 'target' }
$targets = [ordered]@{ arm64 = 'aarch64-unknown-linux-musl'; armv7 = 'armv7-unknown-linux-musleabihf' }
$manifest = [IO.File]::ReadAllText("$PSScriptRoot/plugin.json")

# Иначе в готовый файл попали бы пути этого компьютера вместе с именем пользователя.
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
$env:CARGO_ENCODED_RUSTFLAGS = "--remap-path-prefix=$cargoHome=cargo", "--remap-path-prefix=$PSScriptRoot=bt-speakers" -join [char]0x1f

rustup target add $targets.Values
if ($LASTEXITCODE) { throw 'rustup: не удалось добавить цели сборки' }
New-Item -ItemType Directory -Force dist | Out-Null
foreach ($arch in $targets.Keys) {
    cargo build --release --locked --target $targets[$arch]
    if ($LASTEXITCODE) { throw "cargo: сборка для $arch не удалась" }
    $stage = Join-Path ([IO.Path]::GetTempPath()) "bt-speakers-$arch"
    New-Item -ItemType Directory -Force $stage | Out-Null
    Copy-Item "$targetDir/$($targets[$arch])/release/bt-speakers" $stage -Force
    # Без BOM: с ним ядро не прочитает plugin.json.
    [IO.File]::WriteAllText("$stage/plugin.json", $manifest.Replace('"arch": "arm64"', "`"arch`": `"$arch`""))
    Compress-Archive "$stage/plugin.json", "$stage/bt-speakers", icon.svg, LICENSE "dist/jarvis-plugin-$arch.zip" -Force
}
# По этому файлу ядро проверяет архив. Без него плагин не обновится сам.
$sums = Get-ChildItem dist/*.zip | ForEach-Object { "$((Get-FileHash $_ -Algorithm SHA256).Hash.ToLower())  $($_.Name)`n" }
[IO.File]::WriteAllText("$PSScriptRoot/dist/SHA256SUMS", -join $sums)
Get-ChildItem dist | Select-Object Name, Length
