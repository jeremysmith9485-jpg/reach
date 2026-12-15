# Reach Packaging & Release Signing

## Windows (`Reach-Windows-x64.msi` + Virtual Display Driver)
- Built with WiX Toolset v5 (`packaging/windows/Reach.wxs` + `packaging/windows/sign-and-package.ps1`).
- Installs `Reach.exe`, `README.md`, and `driver/` (`install.ps1`, `uninstall.ps1`, `build.ps1`, `vdd_settings.xml`, `LICENSE`) under `C:\Program Files\Reach\`.
- Optional Authenticode signing in CI: add repository secrets:
  - `WINDOWS_CERT_PFX_BASE64`: Base64-encoded `.pfx` code-signing certificate
  - `WINDOWS_CERT_PASSWORD`: `.pfx` password

## CachyOS / Arch Linux (`packaging/arch/PKGBUILD`)
Install directly from GitHub Releases on CachyOS or Arch Linux:
```bash
cd packaging/arch
updpkgsums # optional, if verifying release tarball hash
makepkg -si
```

## Android (`Reach-arm64.apk`)
- Uses `android/app/build.gradle.kts` optional release keystore configuration (`REACH_KEYSTORE_PATH`, `REACH_KEYSTORE_PASSWORD`, `REACH_KEY_ALIAS`, `REACH_KEY_PASSWORD`), falling back to debug signing when unset.
- Optional APK release signing in CI: add repository secrets:
  - `ANDROID_KEYSTORE_BASE64`: Base64-encoded `.jks` / `.keystore`
  - `ANDROID_KEYSTORE_PASSWORD`
  - `ANDROID_KEY_ALIAS`
  - `ANDROID_KEY_PASSWORD`
