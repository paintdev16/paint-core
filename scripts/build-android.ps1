param(
    [string]$Abi = "arm64-v8a",
    [switch]$Debug
)

$ErrorActionPreference = "Stop"

$Root = Resolve-Path (Join-Path $PSScriptRoot "..")
Push-Location $Root

try {
    if (-not $env:ANDROID_NDK_HOME) {
        $SdkRoot = if ($env:ANDROID_HOME) { $env:ANDROID_HOME } else { Join-Path $env:LOCALAPPDATA "Android\Sdk" }
        $NdkDir = Get-ChildItem (Join-Path $SdkRoot "ndk") -Directory | Sort-Object Name -Descending | Select-Object -First 1
        if (-not $NdkDir) {
            throw "No se encontró Android NDK en $SdkRoot\ndk"
        }
        $env:ANDROID_NDK_HOME = $NdkDir.FullName
    }

    $Profile = if ($Debug) { "debug" } else { "release" }
    $Args = @("ndk", "-t", $Abi, "--platform", "26", "build", "--locked", "--offline", "--features", "native-youtube", "--lib")
    if (-not $Debug) {
        $Args += "--release"
    }

    Write-Host "Compilando libpaint_core.so para $Abi ($Profile)..."
    & cargo @Args
    if ($LASTEXITCODE -ne 0) {
        exit $LASTEXITCODE
    }

    $Dist = Join-Path $Root "android\dist"
    $JniOut = Join-Path $Dist "jniLibs\$Abi"
    New-Item -ItemType Directory -Force -Path $JniOut | Out-Null

    $TargetTriple = switch ($Abi) {
        "arm64-v8a"   { "aarch64-linux-android" }
        "armeabi-v7a" { "armv7-linux-androideabi" }
        "x86_64"      { "x86_64-linux-android" }
        default       { throw "ABI no soportada: $Abi" }
    }

    $SoPath = Join-Path $Root "target\$TargetTriple\$Profile\libpaint_core.so"
    Copy-Item -Force $SoPath (Join-Path $JniOut "libpaint_core.so")
    Copy-Item -Force -Recurse (Join-Path $Root "android\src\main\java") $Dist
    Copy-Item -Force -Recurse (Join-Path $Root "android\src\main\kotlin") $Dist

    Write-Host "SDK Android generado en: $Dist"
} finally {
    Pop-Location
}
