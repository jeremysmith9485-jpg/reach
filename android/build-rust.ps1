$ErrorActionPreference = "Stop"

$RootDir = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
Push-Location $RootDir
try {
    if (-not $env:ANDROID_HOME) {
        $defaultSdk = Join-Path $env:LOCALAPPDATA "Android\Sdk"
        if (Test-Path $defaultSdk) { $env:ANDROID_HOME = $defaultSdk }
    }
    if (-not $env:ANDROID_NDK_HOME -and $env:ANDROID_HOME) {
        $ndkRoot = Join-Path $env:ANDROID_HOME "ndk"
        if (Test-Path $ndkRoot) {
            $latest = Get-ChildItem $ndkRoot -Directory | Sort-Object Name -Descending | Select-Object -First 1
            if ($latest) { $env:ANDROID_NDK_HOME = $latest.FullName }
        }
    }

    Write-Host "Using ANDROID_NDK_HOME=$($env:ANDROID_NDK_HOME)"
    Write-Host "Building reach-android (arm64-v8a) via cargo-ndk..."
    $JniArmDir = "android/app/src/main/jniLibs/arm64-v8a"
    New-Item -ItemType Directory -Force $JniArmDir | Out-Null
    cargo ndk -t arm64-v8a -P 29 -o android/app/src/main/jniLibs build --release -p reach-android
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    # cargo-ndk copies any transitive cdylib artifacts in target/release; keep only libreach_android.so.
    Get-ChildItem $JniArmDir -Filter "*.so" | Where-Object { $_.Name -ne "libreach_android.so" } | Remove-Item -Force

    Write-Host "Generating UniFFI Kotlin bindings..."
    cargo run -p reach-android --features bindgen --bin uniffi-bindgen -- `
        generate `
        --library "$JniArmDir/libreach_android.so" `
        --language kotlin `
        --out-dir android/app/src/main/java
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $Strip = Join-Path $env:ANDROID_NDK_HOME "toolchains\llvm\prebuilt\windows-x86_64\bin\llvm-strip.exe"
    if (Test-Path $Strip) {
        Write-Host "Stripping debug symbols from libreach_android.so..."
        & $Strip --strip-unneeded "$JniArmDir/libreach_android.so"
    }

    Write-Host "Done: JNI lib + Kotlin bindings generated."
}
finally {
    Pop-Location
}
