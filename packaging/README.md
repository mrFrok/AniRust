# Distribution packages

A published stable GitHub Release starts the distribution workflow. For a
release that already exists, run **Distribution packages** with its tag. The
workflow uploads `distribution-v<version>` with the AUR source and binary
recipes, the Homebrew tap files and the validated WinGet manifests.

## Publishing

- **AUR** publishes `anirust` and `anirust-bin` from the latest stable release.
  Register a dedicated SSH public key in the maintainer's AUR account, save its
  private key as the repository secret `AUR_SSH_PRIVATE_KEY`, and set the
  repository variable `PUBLISH_AUR` to `true`. [AUR submission guidelines](https://wiki.archlinux.org/title/AUR_submission_guidelines)
- **Homebrew** publishes a Linux formula and an Apple silicon cask to the
  [AniRust tap](https://github.com/mrFrok/homebrew-anirust). The tap's write
  deploy key is stored in `HOMEBREW_TAP_DEPLOY_KEY`. Set `PUBLISH_HOMEBREW` to
  `true` to update the tap after each stable release.
- **Nix** takes its version from the Cargo workspace and uses the committed
  `flake.lock`. With flakes enabled, run
  `nix profile install github:mrFrok/AniRust#anirust` on x86_64 or aarch64 Linux.
  Tags that include the flake can also be used as the profile input ref.
- **Flatpak** is built by the release workflow and shipped in GitHub Releases.
- **WinGet** uses the released x64 Inno Setup executable, its SHA-256 and the
  installer product code. To submit manually, run `winget validate --manifest
  <dir>` on Windows and open a pull request with the generated version directory
  in `microsoft/winget-pkgs`. To submit from Actions, set `PUBLISH_WINGET` to
  `true` and save a classic GitHub token with `public_repo` scope as
  `WINGET_CREATE_GITHUB_TOKEN`. Microsoft runs its own validation before the
  package becomes searchable as `mrFrok.AniRust`.
  [Microsoft submission guide](https://learn.microsoft.com/en-us/windows/package-manager/package/repository) · [WingetCreate token setup](https://github.com/microsoft/winget-create/blob/main/doc/token.md)

## Pinned downloads

`sources.sha256` pins, by file name, the build inputs the packaging scripts
download: mpv, nv-codec-headers, VapourSynth, vs-mlrt, the RIFE plugin and its
models, the CUDA redistributables, OpenVINO, ROCm and the vendors' runtimes.
`verified-fetch.sh` fetches through it: the bytes go to a temporary file beside
the destination and are moved into place only once the digest matches, so a
failed download never leaves something a later, cached build would take for
whole. Update the digest together with the version in the download script;
the program embeds the same file and checks the runtimes it downloads against
it (`gui/src/runtimes.rs`). Sources that already carry their own pin — the
Flatpak manifest's archives, the AppImage tools, the installer's Inno Setup,
the VapourSynth package — are checked where they are downloaded, and licence
files are taken from a commit rather than a branch.

## Third-party notices

`notices.sh` copies the notices for Anime4K's shaders, the Inter font and the
Material components into the package's licence directory. The Arch and Debian
recipes name the same files directly.

The Linux tarball and AppImage also take `mpv-licenses/` next to the bundled
`libmpv.so.2`. `build-libmpv.sh` creates both. When overriding `LIBMPV`,
provide `Copyright`, `LICENSE.GPL` and `LICENSE.LGPL` from that build in
the adjacent `mpv-licenses/` directory.
