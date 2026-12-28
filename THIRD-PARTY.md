# Third-party distribution

Maxa Device's own code is licensed under Apache-2.0. Dependencies retain their original licenses; the project license does not relicense vendored code or bundled executables.

## Installed components

| Component | Source/version | Distribution materials |
| --- | --- | --- |
| Rust backend and Tauri | Exact versions and registry checksums in `src-tauri/Cargo.lock` | `licenses/THIRD-PARTY-NOTICES.txt`; matching package sources in the release's `third-party-sources.tar.gz` |
| Tauri JavaScript API and Vite runtime helpers | Exact versions in `package-lock.json` | Same notices and source archive |
| ripgrep | 15.1.0, official Windows MSVC archive | Original `COPYING`, `LICENSE-MIT`, and `UNLICENSE` in the System pack; upstream URL and archive SHA-256 in `components.json` |
| Phone ripgrep | [15.1.0](https://github.com/BurntSushi/ripgrep/tree/af60c2de9d85e7f3d81c78601669468cf02dabab), MIT or Unlicense, local build `15.1.0-maxa.2` | Mobile pack `licenses/phone-rg-15.1.0-maxa.2-NOTICES.txt`: upstream `COPYING`, `LICENSE-MIT`, `UNLICENSE`, linked crate texts including WHATWG, Rust standard library copyrights and Android NDK sysroot/toolchain notices |
| Android Debug Bridge | Platform Tools 37.0.1, official Windows archive | Only unchanged `adb.exe`, `AdbWinApi.dll`, `AdbWinUsbApi.dll`, `NOTICE.txt`, and `source.properties`; upstream URL and archive SHA-256 in `components.json` |
| Android helper | uiautomator-server-jar 0.4.0, local build `0.4.0-maxa.3`, MIT | `licenses/u2-server-LICENSE`, `licenses/u2-server-NOTICE`, upstream commit and hashes, patches and reproducible build inputs in `vendor/u2-server/` |
| Vendored adbutils-rs | 0.1.0 with documented local changes, MIT | `src-tauri/vendor/adbutils-rs/LICENSE` and `MAXA_UPSTREAM.json`; source also included in the dependency-source archive |
| Ported automation implementations | Windows-MCP (MIT), Mobile-MCP (Apache-2.0), Cua Driver `0.87.0` (`ad1db71136ee4dcdf7e3e1b9b1ba4393582befe5`, MIT) | Original attribution/license files in `licenses/` (`licenses/cua-driver-LICENSE`, `licenses/cua-driver-MAXA_UPSTREAM.json`) |

The Mobile pack deliberately excludes `fastboot`, `mke2fs`, F2FS tools, SQLite tools, and `libwinpthread`. They are not required by the App and are not redistributed. Google's complete aggregate `NOTICE.txt` is retained unmodified; notices for omitted tools are not a claim that those tools ship in this product. The included ADB binaries import only the two bundled ADB libraries and Windows system libraries.

## Mobile pack: Android search

On Linux x86-64 run `bash scripts/build-phone-rg.sh <new-output-directory>` with Rust 1.92.0 (including `rust-docs` and `aarch64-linux-android` std), jq, curl, unzip and GNU coreutils. The build uses the checksummed crates.io archive and its unchanged `Cargo.lock`, not the App's dependency graph. It checks the NDK r28c archive even when cached. `components.json` pins the upstream commit, inputs, static ELF and generated notices. Copy **both** outputs unmodified into `build-packs.ps1`'s `-RuntimeArchives` directory alongside the Windows archives. A missing or mismatched file blocks packaging. Keep the notices with the Mobile pack; do not distribute the build toolchain.

This build statically links Bionic and Maxa's Apache-2.0 `src-tauri/src/mobile/search/guard.c` (descriptor-relative search root and no-follow opens). It does not include PCRE2. When upgrading Rust or rg, recheck the intercepted Android libc calls and the link/restricted-tree tests before accepting new hashes. The Windows host verifies `helper/phone-rg-15.1.0-maxa.2-aarch64-linux-android` and stages it on demand only on Android arm64 API 30+ via the selected ADB connection. This component is independent of both the Windows System pack and the Termux Agent.

## Android distribution
The same-version headless Android arm64 Agent is independently licensed under Apache-2.0. The combined companion APK incorporating Termux:API source from `fc26ce17e3badf85d4df191af364fcf7798047f1` is distributed under GPLv3. The APK includes upstream attribution, GPLv3, changes and the exact corresponding source archive checksum under `assets/licenses/` and `assets/embedded-api-source.json`. Windows bundles the same APK, source archive and checksums as the standalone build. Release `SHA256SUMS` must include the Agent tarball, install script, standalone APK, companion source archive and Windows installer. Follow `android/companion/licenses/SOURCE.md` for matching build inputs and dependency sources before distributing either APK copy. Do not redistribute signing keys.

Termux is user-installed; the Termux:API plugin is not required or bundled. All software running under the Termux UID is trusted with the Agent identity, pairing credentials and enabled companion capabilities.
## Release obligations

Before building an installer, run `npm run prepare:licenses`. It reads the locked Windows dependency graph, retains dependency license texts, and creates the matching dependency-source archive, including the MPL-2.0 packages. Generated notices are bundled with the installer. Publish `third-party-sources.tar.gz` with that same release; do not substitute sources from another lockfile or version.

Each public release also includes `LICENSE`, this file, `components.json`, the built pack manifest, and SHA-256 checksums. Upstream binary archives and all dependency locks remain pinned. Keep required attribution files and source access when redistributing the release. No proprietary Windows SDK, compiler, WebView2 installer, or developer credentials are copied into the component packs.
