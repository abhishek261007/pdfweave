#Requires -Version 7.3
# Package the current commit and generate the example PDF from source.
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
Push-Location (Split-Path -Parent $PSScriptRoot)
try {
    if (-not $IsWindows -or (rustc -vV) -notcontains 'host: x86_64-pc-windows-msvc') {
        throw 'Use the Windows x64 MSVC Rust toolchain.'
    }
    if (git status --porcelain) {
        throw 'Commit pending changes first so the source ZIP matches the binaries.'
    }

    cargo build --release --locked --target-dir target --bin pdfweave --example proof
    cargo build --release --locked --target-dir studio/target --manifest-path studio/Cargo.toml
    $version = (.\target\release\pdfweave.exe --version).Split(' ')[1]
    $name = "pdfweave-$version"
    $dist = New-Item -ItemType Directory -Force -Path dist
    $windows = Join-Path $dist "$name-windows-x64.zip"
    $source = Join-Path $dist "$name-source.zip"
    $stage = New-Item -ItemType Directory -Path "target/package-$([guid]::NewGuid())"
    try {
        Copy-Item target/release/pdfweave.exe, studio/target/release/pdfweave-studio.exe, README.md, LICENSE -Destination $stage
        $docs = New-Item -ItemType Directory -Path "$stage/docs"
        Copy-Item docs/studio.png -Destination $docs
        $examples = New-Item -ItemType Directory -Path "$stage/examples"
        Copy-Item examples/proof.rs, examples/verify.rs -Destination $examples
        .\target\release\examples\proof.exe "$stage/proof.pdf"
        Compress-Archive -Path "$stage/*" -DestinationPath $windows -Force
    } finally {
        Remove-Item -LiteralPath $stage -Recurse -Force
    }
    git archive --format=zip "--prefix=$name/" "--output=$source" HEAD
    $sums = Get-FileHash -Algorithm SHA256 -Path $windows, $source | ForEach-Object {
        "$($_.Hash.ToLowerInvariant())  $(Split-Path -Leaf $_.Path)"
    }
    Set-Content -LiteralPath "$dist/$name-SHA256SUMS.txt" -Value $sums -Encoding ascii
    $sums
} finally {
    Pop-Location
}
