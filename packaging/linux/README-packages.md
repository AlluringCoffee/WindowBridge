# Linux Native Distribution Packages (`.deb`, `.rpm`, AUR)

WindowBridge provides recipes for Debian/Ubuntu (`.deb`), Fedora/RHEL/openSUSE (`.rpm`), and Arch
Linux / CachyOS (AUR `PKGBUILD`) in addition to the rootless single-file `.run` installer.

## Layout & Bundled LGPLv2.1 FFmpeg

All three packages install the real binaries into `/usr/lib/windowbridge/` (or `/usr/lib64/windowbridge/`
on 64-bit RPM distributions) and symlink `/usr/bin/windowbridge` and `/usr/bin/windowbridge-ui` to
them. Because `wb-codec` resolves `$ORIGIN/lib` via `canonicalize(current_exe)`, optional bundled
LGPLv2.1 FFmpeg 9.1 libraries (`libavcodec.so.63`, `libavutil.so.61`) placed in `lib/` next to the
binaries are picked up automatically without conflicting with system FFmpeg. When not bundled,
WindowBridge dynamically loads the distribution's system FFmpeg via `dlopen` (or runs in lossless
LZ4 tile mode if FFmpeg is absent).

Every package installs:
- `LICENSE`, `LICENSE-MIT`, `LICENSE-APACHE`
- `THIRD-PARTY-NOTICES.txt` (including verbatim `OFL-1.1` and `Ubuntu-font-1.0` texts for `egui`)
- `FFMPEG-LGPL-NOTICE.txt` (and `COPYING.LGPLv2.1` whenever bundled FFmpeg libraries are included)
- `windowbridge.desktop`, `windowbridge.svg`, and the `systemd --user` unit `windowbridge.service`

## Building `.deb` (Debian / Ubuntu)

```bash
# Using system FFmpeg at runtime:
bash packaging/linux/deb/build-deb.sh

# Or bundling a pure-LGPLv2.1 FFmpeg 9.1 build:
bash packaging/linux/deb/build-deb.sh --ffmpeg-lib-dir /path/to/ffmpeg-lgpl/lib
```

## Building `.rpm` (Fedora / RHEL / openSUSE)

```bash
# Place WindowBridge-1.7.0.tar.gz in ~/rpmbuild/SOURCES/, then:
rpmbuild -bb packaging/linux/rpm/windowbridge.spec

# Or with bundled LGPLv2.1 FFmpeg 9.1:
rpmbuild -bb --with bundled_ffmpeg \
  --define 'ffmpeg_lib_dir /path/to/ffmpeg-lgpl/lib' \
  packaging/linux/rpm/windowbridge.spec
```

## Building for Arch Linux / CachyOS (AUR)

```bash
cd packaging/linux/aur
# After tagging v1.7.0 on GitHub, run `updpkgsums` and `makepkg --printsrcinfo > .SRCINFO`.
makepkg -si
```
