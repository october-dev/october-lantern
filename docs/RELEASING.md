# Releasing October Lantern

Every platform ships the same version, from the same commit, as one release in
[harshsaver/october-lantern-releases](https://github.com/harshsaver/october-lantern-releases):
the Mac DMG and its appcast, the Windows installer and zip, and the Linux bundle. Installed
copies update from there: the Mac through Sparkle's `appcast.xml`, Windows and Linux from the
latest release's files.

## 1. Version

Set the same version in `engine/Cargo.toml` and `desktop/Cargo.toml` (`scripts/check.sh`
refuses a mismatch), update the lock files and the "beta (vX)" line in `docs/PRODUCT.md`:

```sh
cd engine && cargo update -p lantern-engine --offline && cd ..
cd desktop && cargo update -p lantern-desktop --offline && cd ..
```

Commit ("0.x.y") and push to `main`.

## 2. Mac (on a Mac with the Developer ID certificate)

```sh
scripts/release.sh                       # signed, notarized DMG and appcast in build/
scripts/publish.sh "Release notes"        # the GitHub release and the appcast
```

Publish the Mac first: it creates the release with its notes; Windows and Linux add their files
to it.

## 3. Windows and Linux (built by GitHub Actions)

Run the **Windows release bundle** and **Linux release bundle** workflows on `main`
(Actions › the workflow › Run workflow, or `gh workflow run windows-release.yml --ref main`).
Each builds, tests, packages and (Windows) signs, then uploads the files as the run's
artifact. Then, from a checkout of the same commit:

```sh
scripts/publish-desktop.sh windows <run id>
scripts/publish-desktop.sh linux <run id>
```

The script checks the version, the checksums, the update source and (Windows) the signatures
before uploading, and never replaces a published file.

## 4. winget (after the Windows installer is published)

`windows/winget/<version>/` holds the reviewed winget manifest for a release (version, installer
and en-US locale files). It is the copy we check and test here; Windows users only get it once the
same files are merged into [microsoft/winget-pkgs](https://github.com/microsoft/winget-pkgs) at
`manifests/o/October/Lantern/<version>/`, which is a separate pull request there. A manifest can
only be written once its release is published, since it needs the installer's hash.

**Keep `RequireExplicitUpgrade: true` in every manifest.** Lantern updates itself into
`%LOCALAPPDATA%\October Lantern\releases` without changing the version Windows recorded for the
installer, so a bulk `winget upgrade --all` could otherwise install an older catalogue version over
a newer self-updated copy. The flag keeps Lantern out of bulk upgrades for installs winget tracks.

### Review the metadata against its sources

| Manifest field | Must match |
|---|---|
| `PackageVersion` | `engine/Cargo.toml` of the released commit |
| `InstallerUrl` | the release's versioned asset (`.../releases/download/v<version>/October-Lantern-windows-x86_64-setup.exe`), never `latest` |
| `InstallerSha256` | the release's `October-Lantern-windows-x86_64-setup.exe.sha256` |
| `InstallerType: inno`, `Scope: user` | `windows/installer.iss` is Inno Setup with `PrivilegesRequired=lowest` |
| `ProductCode` | `AppId` in `windows/installer.iss` (one `{`), followed by `_is1` |
| `MinimumOSVersion` | `MinVersion` in `windows/installer.iss` |
| `Dependencies` | `Microsoft.VCRedist.2015+.x64`, because `october-lantern.exe` and `lantern-engine.exe` import `VCRUNTIME140.dll` and a clean Windows doesn't have it. Drop it only after the build links the runtime statically and Lantern still starts on a Windows with no Visual C++ runtime |
| `Publisher`, `PackageName` | `AppPublisher`, `AppName` in `windows/installer.iss` |
| `Copyright`, `License` | `NOTICE`, `LICENSE` |
| `ReleaseDate`, `ReleaseNotesUrl` | the release page |

### Validate and test on Windows

On a clean Windows machine ([Windows Sandbox](https://learn.microsoft.com/windows/security/application-security/application-isolation/windows-sandbox/) works, but it ships
without winget: install winget there first, following Microsoft's
[winget-on-Sandbox instructions](https://learn.microsoft.com/en-us/windows/package-manager/winget/#install-winget-on-windows-sandbox),
or use winget-pkgs' [SandboxTest.ps1](https://github.com/microsoft/winget-pkgs/blob/master/doc/tools/SandboxTest.md),
which sets up the environment and tests installation), note the Windows
and winget versions (`ver`, `winget --version`), then:

```powershell
# once, from an administrator shell: allow installing from local manifests
winget settings --enable LocalManifestFiles

# from a normal shell
winget validate --manifest windows\winget\<version>
winget install --manifest windows\winget\<version>          # finishes without installer choices
winget list --name "October Lantern" --exact --scope user --details   # name, publisher, version, per-user location
```

Check the listed version before Lantern's own updater replaces the running copy. winget's silent
install skips the installer's "Open October Lantern" step, so open Lantern from the Start menu and
check that the app and its tray icon appear. Quit Lantern, then:

```powershell
winget uninstall --manifest windows\winget\<version>        # the Apps entry and the Start menu shortcut are gone
```

Repeat from a clean state with `winget install --manifest windows\winget\<version> --silent`. A
local-manifest install isn't tracked under the catalogue id, so don't expect
`winget list October.Lantern` to find it; look it up by name as above. Report any security or
source-agreement prompts.

### Submit, and later versions

For the first submission, open a pull request to microsoft/winget-pkgs with the checked-in files and
the test results. Once `October.Lantern` is in the catalogue, make each new version's manifest with
[wingetcreate](https://github.com/microsoft/winget-create/blob/main/doc/update.md):

```powershell
wingetcreate update October.Lantern --version <version> --urls <InstallerUrl> --out build\winget
```

Review what it generates against the table above (especially `ReleaseDate`, `ReleaseNotesUrl` and
`RequireExplicitUpgrade: true`), copy it to `windows/winget/<version>/`, run the validate and
install tests, then submit the reviewed folder (`wingetcreate submit windows\winget\<version>`,
or a pull request by hand).

After the first catalogue publication, install once from the source (`winget install
October.Lantern`) and confirm that `winget list October.Lantern` matches the installed copy and that
`winget upgrade --all` leaves Lantern out. The local-manifest test above can't check source
tracking.

## 5. AUR (after the Linux bundle is published)

`linux/aur/` holds the reviewed AUR package files (`PKGBUILD`, `.SRCINFO` and
`dev.october.lantern.desktop`) for `october-lantern-bin`. It is the copy we check and test here;
Arch users get it once the same files are pushed to the AUR git repository
(`ssh://aur@aur.archlinux.org/october-lantern-bin.git`), which is a separate step. The package
installs directly from the published `October-Lantern-linux-x86_64.tar.gz` release bundle (it does
not rebuild from source) and can only be updated after that release is published and its SHA-256 is
known.

**Updates and removal.** In 0.6.22, automatic updates are on by default. Lantern installs a newer
release under `$XDG_DATA_HOME/october-lantern/releases/<tag>-<id>/` (normally under `~/.local/share`)
and restarts into it when idle. Its user launcher takes priority over the packaged launcher, and
Open at login moves to the new copy when enabled. Pacman leaves that copy behind. Settings ›
Uninstall can remove user data before failing to trash the system bundle. Use pacman to remove the
package. Turn off hooks and Open at login first if you want those integrations removed.

### Review the metadata against its sources

| PKGBUILD field | Must match |
|---|---|
| `pkgver` | `engine/Cargo.toml` of the released commit |
| `source_x86_64` | the release's versioned asset (`.../releases/download/v${pkgver}/October-Lantern-linux-${CARCH}.tar.gz`), renamed locally with `${pkgver}` so shared `SRCDEST` caches don't collide |
| `sha256sums_x86_64` | the release's `October-Lantern-linux-x86_64.tar.gz.sha256` |
| `sha256sums` | `sha256sum linux/aur/dev.october.lantern.desktop` |
| `license` | `LICENSE` and `OCTOBER-BUS-LICENSE` (`Apache-2.0`) |
| `depends` | `glibc`, `hicolor-icon-theme`, `libglvnd`, `libxcursor`, `libxi`, `libxkbcommon-x11`, `libxrandr` (needed by `winit`/`eframe` on X11/XWayland), `tmux` (used to start sessions), `xdg-desktop-portal` and `xdg-desktop-portal-impl` (the desktop must provide FileChooser for New Session, with `xdg-desktop-portal-gtk` available where the existing backend lacks it), and `xdg-utils` (`xdg-open` for browser sign-in and links) |
| `optdepends` | `gnome-shell-extension-appindicator` (tray icon on GNOME), `libsecret` (save sign-in and AI keys with a Secret Service keyring), `pipewire-audio` (record microphone audio for dictation), `whisper-cpp` (transcribe dictation locally), `xdg-desktop-portal-gtk` (folder picker when the desktop backend lacks FileChooser), and `xorg-xwayland` (edge pill on Wayland) |
| `.SRCINFO` | regenerated with `makepkg --printsrcinfo > .SRCINFO` after any `PKGBUILD` edit |

### Validate and test on Arch Linux

On a clean Arch Linux machine or container (`archlinux:latest` with `base-devel`, `namcap`,
`desktop-file-utils`, and the appropriate portal provider for the test desktop), run from
`linux/aur/` as a non-root user:

```sh
makepkg --printsrcinfo > .SRCINFO
makepkg -s --noconfirm
namcap PKGBUILD
package_file=$(makepkg --packagelist)
namcap "$package_file"
sudo pacman -U --noconfirm "$package_file"
desktop-file-validate /usr/share/applications/dev.october.lantern.desktop
/usr/bin/october-lantern --check-sidecar
```

For an optional headless check, use a disposable checkout of the released commit with no existing
`build/` directory. From its root, run `mkdir build && ln -s /usr/lib/october-lantern build/linux && python3 scripts/smoke-linux.py --bus`. This tests the installed engine and Bus.

For the interactive check, launch from the app menu on a clean Arch desktop profile. Confirm the
edge pill and tray icon. With a supported agent installed but no agents running or remembered
folders, open New Session from a terminal context, choose a project folder and start an In Lantern
session. Confirm the published candidate directs updates and removal to the package manager. Quit
Lantern, then verify clean removal (confirming `/usr/bin/october-lantern`,
`/usr/lib/october-lantern`, `/usr/share/applications/dev.october.lantern.desktop`, and
`/usr/share/icons/hicolor/256x256/apps/dev.october.lantern.png` are gone):

```sh
sudo pacman -Rns --noconfirm october-lantern-bin
```

### Publish, and later versions

**Do not publish 0.6.22 to the AUR.** For the first submission, use a released bundle that delegates
updates and removal to the package manager (#19, #53). Update the version and checksum and repeat
validation before pushing.

Push the reviewed `PKGBUILD`, `.SRCINFO` and `dev.october.lantern.desktop` to
`ssh://aur@aur.archlinux.org/october-lantern-bin.git`. For each later release, bump `pkgver`, reset
`pkgrel=1`, update `sha256sums_x86_64` from the release's `.sha256`, regenerate `.SRCINFO` with
`makepkg --printsrcinfo > .SRCINFO`, and rerun the build and install checks above before pushing.


## Linux .deb package (after the Linux bundle is published)

`scripts/package-deb.sh` repacks a Linux release tarball (`October-Lantern-linux-<arch>.tar.gz`,
built by `scripts/package-linux.sh` or downloaded from
[harshsaver/october-lantern-releases](https://github.com/harshsaver/october-lantern-releases))
into a Debian/Ubuntu `.deb` (`october-lantern_<version>_<deb-arch>.deb` plus `.sha256`) without
rebuilding from source. The desktop entry template lives at
`linux/deb/dev.october.lantern.desktop`.

**Do not publish a `.deb` built from 0.6.22.** Use the example below for local validation only.
Publish the first package from a released Linux bundle that delegates updates and removal to the
package manager (#19, #53).

In 0.6.22, automatic updates are on by default. Lantern checks about 30 seconds after launch and
then daily. It installs a newer release under `$XDG_DATA_HOME/october-lantern/releases/<tag>-<id>/`
(normally under `~/.local/share`) and restarts into it when idle. Its user launcher takes priority
over the packaged launcher. Open at login moves to the new copy when enabled. Removing or purging
the package leaves that copy and its launcher behind.

Settings › Uninstall can remove hooks, credentials, data and settings before failing to trash the
root-owned application directory. Use `apt` to remove the package. Turn off hooks and Open at login
first if you want those integrations removed.

Download the tarball and its `.sha256` from the same versioned release into `build/`. Verify the
checksum before packaging. Use the release number without the `v` prefix. On a Debian or Ubuntu
build host, have `dpkg-deb` and `readelf` (binutils) available. The script doesn't run the bundled
programs. Installing the result needs at least the detected `libc6` (2.43 for the 0.6.22 build,
available on Ubuntu 26.04).

```sh
(cd build && sha256sum -c October-Lantern-linux-x86_64.tar.gz.sha256) &&
  scripts/package-deb.sh --tarball build/October-Lantern-linux-x86_64.tar.gz --version 0.6.22
```

For a later release, update the version in both examples and repeat validation. Until an APT
repository exists, users install each newer `.deb` themselves.

### Layout and metadata

| Field / Path | Value |
|---|---|
| Bundle directory | `/usr/lib/october-lantern/` (keeps `lantern-engine`, `october-bus`, icon, licenses, and GNOME extension beside `october-lantern`) |
| Launcher symlink | `/usr/bin/october-lantern` → `../lib/october-lantern/october-lantern` |
| Desktop entry & icon | `/usr/share/applications/dev.october.lantern.desktop`, `/usr/share/pixmaps/dev.october.lantern.png` |
| `Depends` | `libc6` (minimum version detected from the tarball's ELF binaries), `libegl1`, `libgcc-s1`, `libgl1`, `libwayland-client0`, `libwayland-egl1`, `libx11-6`, `libx11-xcb1`, `libxcursor1`, `libxi6`, `libxkbcommon-x11-0`, `libxrandr2`, `tmux` (session launching), `xdg-desktop-portal` and `xdg-desktop-portal-gtk \| xdg-desktop-portal-gnome \| xdg-desktop-portal-kde \| xdg-desktop-portal-lxqt` (New Session needs an active FileChooser provider), `xdg-utils` (`xdg-open` for browser sign-in and links), `xz-utils` (October Harness uses `xz-utils` to unpack Node.js) |
| `Recommends` | `libsecret-tools` (`secret-tool` and an unlocked Secret Service keyring allow Lantern to remember sign-in and personal AI keys) |
| `Suggests` | `gnome-shell-extension-appindicator` (enable for the GNOME tray), `pipewire-bin` (`pw-record` for dictation, which also needs Whisper), `xwayland` (edge pill on Wayland) |

### Validate on a clean Debian or Ubuntu system

For the 0.6.22 example, use a disposable Ubuntu 26.04 amd64 container with `build/` available. Run
the following as root in the container. Check the architecture, version and dependency fields and
confirm the engine reports the same version as the package.

```sh
set -e
deb=./build/october-lantern_0.6.22_amd64.deb
(cd build && sha256sum -c october-lantern_0.6.22_amd64.deb.sha256)
dpkg-deb -I "$deb"
apt-get update
apt-get install -y "$deb"
/usr/bin/october-lantern --check-sidecar
apt-get install -y lintian desktop-file-utils
desktop-file-validate /usr/share/applications/dev.october.lantern.desktop
apt-get purge -y october-lantern
lintian --display-info "$deb"
```

Confirm that the launcher symlink, bundle directory, desktop entry and pixmaps icon are gone after
removal. Review the complete Lintian output, including any errors inherited from the prebuilt
binaries.

Before publishing, launch the candidate from the app menu on a clean desktop profile. Confirm the
edge pill and tray icon. With no agents running or remembered folders, open New Session from a
terminal context, choose a project folder and start a session. Test first-time October Harness
setup and saved sign-in across a restart. Confirm that the candidate directs updates and removal to
the package manager.

## Windows code signing (Azure Artifact Signing)

Unsigned builds make Windows show "Windows protected your PC", so `publish-desktop.sh` refuses
them unless `ALLOW_UNSIGNED=1`. To sign with
[Azure Artifact Signing](https://learn.microsoft.com/azure/artifact-signing/) (formerly
Trusted Signing):

0. Check eligibility first: Public Trust validates an organization registered in the US, Canada,
   the EU, the UK or a few other countries (individuals: US and Canada only), with a website and
   two email addresses on its own domain, and Microsoft may require about three years of tax
   history. It needs a pay-as-you-go Azure subscription (Basic is $9.99 a month, billed from the
   day the account is created), and validation takes 1 to 20 business days. If it fails, delete
   the account, and use a `.pfx` from a commercial certificate authority instead (below).
1. In the Azure portal, open the Artifact Signing account and complete **identity validation**,
   then create a **certificate profile** (Public Trust).
2. Create an app registration (Microsoft Entra ID › App registrations) with a client secret, and
   give it the **Artifact Signing Certificate Profile Signer** role on the signing account.
3. In this repository's settings (Secrets and variables › Actions), add:

   | Kind | Name | Value |
   |---|---|---|
   | Variable | `AZURE_SIGNING_ENDPOINT` | the account's endpoint, e.g. `https://eus.codesigning.azure.net/` |
   | Variable | `AZURE_SIGNING_ACCOUNT` | the signing account's name |
   | Variable | `AZURE_SIGNING_PROFILE` | the certificate profile's name |
   | Secret | `AZURE_TENANT_ID` | the app registration's tenant (directory) id |
   | Secret | `AZURE_CLIENT_ID` | the app registration's client (application) id |
   | Secret | `AZURE_CLIENT_SECRET` | the client secret |

The next Windows release run signs every program and the installer
(`scripts/sign-windows.ps1`, using Microsoft's pinned signtool plug-in) and records it in the
build's `release-info.json`. A `.pfx` certificate works instead: the `WINDOWS_CERTIFICATE`
(base64) and `WINDOWS_CERTIFICATE_PASSWORD` secrets.
