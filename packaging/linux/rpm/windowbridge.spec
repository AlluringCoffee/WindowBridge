# RPM spec for WindowBridge (Fedora / RHEL / openSUSE)
#
# Standard distro build (dynamically loads system FFmpeg at runtime via dlopen):
#   rpmbuild -bb packaging/linux/rpm/windowbridge.spec
#
# Self-contained build with bundled LGPLv2.1 FFmpeg 9.1 (libavcodec.so.63 / libavutil.so.61):
#   rpmbuild -bb --with bundled_ffmpeg --define 'ffmpeg_lib_dir /path/to/ffmpeg-lgpl/lib' \
#       packaging/linux/rpm/windowbridge.spec

%bcond_with bundled_ffmpeg
%global debug_package %{nil}
%{!?_userunitdir:%global _userunitdir %{_prefix}/lib/systemd/user}
%if %{with bundled_ffmpeg}
%{!?ffmpeg_lib_dir:%{error:--with bundled_ffmpeg requires --define 'ffmpeg_lib_dir /path/to/lib'}}
%endif

Name:           windowbridge
Version:        1.7.0
Release:        1%{?dist}
Summary:        Multi-PC window teleportation, software KVM, clipboard & encrypted LAN audio

%if %{with bundled_ffmpeg}
License:        (MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-Font-1.0 AND LGPL-2.1-or-later
%else
License:        (MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-Font-1.0
%endif

URL:            https://github.com/AlluringCoffee/WindowBridge
Source0:        %{url}/archive/refs/tags/v%{version}.tar.gz#/%{name}-%{version}.tar.gz

ExclusiveArch:  x86_64 aarch64

BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  pkgconfig
BuildRequires:  python3
BuildRequires:  desktop-file-utils
BuildRequires:  systemd-rpm-macros
BuildRequires:  pkgconfig(x11)
BuildRequires:  pkgconfig(xcb)
BuildRequires:  pkgconfig(xcb-render)
BuildRequires:  pkgconfig(xcb-shape)
BuildRequires:  pkgconfig(xcb-xfixes)
BuildRequires:  pkgconfig(xkbcommon)
BuildRequires:  pkgconfig(wayland-client)
BuildRequires:  pkgconfig(alsa)

Requires:       hicolor-icon-theme
Requires:       libX11.so.6()(64bit)
Requires:       libxcb.so.1()(64bit)
Requires:       libxkbcommon.so.0()(64bit)
Requires:       libwayland-client.so.0()(64bit)
Recommends:     libva
Recommends:     libdrm
Recommends:     pipewire-pulseaudio
Recommends:     wl-clipboard
%if !%{with bundled_ffmpeg}
Suggests:       ffmpeg-libs
%endif

%if %{with bundled_ffmpeg}
# Keep private bundled LGPLv2.1 FFmpeg libraries out of global RPM Provides/Requires.
%global __provides_exclude_from ^%{_libdir}/windowbridge/lib/.*\\.so.*$
%global __requires_exclude ^lib(avcodec|avutil)\\.so\\.(63|61).*$
%endif

%description
WindowBridge sends individual application windows between Windows and Linux
computers over a local network as live, interactive picture-in-picture windows
(bit-exact lossless LZ4 delta tiles when still, low-latency hardware video while
moving), with a 2D multi-PC software KVM, text/PNG clipboard sync, and encrypted
bidirectional LAN audio over mTLS 1.3 QUIC. Zero cloud, zero accounts, zero
telemetry.

%prep
%autosetup -n WindowBridge-%{version}

%build
export CARGO_TARGET_DIR=target
export RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-rpath,\$ORIGIN/lib"
export CARGO_PROFILE_RELEASE_STRIP=symbols
cargo build --release --locked -p wb-app -p wb-ui
python3 tools/third_party_notices.py --root . --out THIRD-PARTY-NOTICES.txt

%install
install -d %{buildroot}%{_bindir} \
           %{buildroot}%{_libdir}/windowbridge \
           %{buildroot}%{_datadir}/applications \
           %{buildroot}%{_datadir}/icons/hicolor/scalable/apps \
           %{buildroot}%{_userunitdir}

# Real binaries live in %%{_libdir}/windowbridge with symlinks in %%{_bindir} so
# `$ORIGIN/lib` and wb-codec's canonicalize(current_exe)/lib resolve private FFmpeg libs.
install -m 0755 target/release/windowbridge %{buildroot}%{_libdir}/windowbridge/windowbridge
install -m 0755 target/release/windowbridge-ui %{buildroot}%{_libdir}/windowbridge/windowbridge-ui
ln -sf ../%{_lib}/windowbridge/windowbridge %{buildroot}%{_bindir}/windowbridge
ln -sf ../%{_lib}/windowbridge/windowbridge-ui %{buildroot}%{_bindir}/windowbridge-ui

%if %{with bundled_ffmpeg}
install -d %{buildroot}%{_libdir}/windowbridge/lib
cp -L "%{ffmpeg_lib_dir}/libavcodec.so.63" %{buildroot}%{_libdir}/windowbridge/lib/libavcodec.so.63
cp -L "%{ffmpeg_lib_dir}/libavutil.so.61" %{buildroot}%{_libdir}/windowbridge/lib/libavutil.so.61
chmod 0755 %{buildroot}%{_libdir}/windowbridge/lib/libavcodec.so.63 %{buildroot}%{_libdir}/windowbridge/lib/libavutil.so.61
if [ ! -f "%{ffmpeg_lib_dir}/COPYING.LGPLv2.1" ]; then
    echo "ERROR: %{ffmpeg_lib_dir}/COPYING.LGPLv2.1 is required when building --with bundled_ffmpeg" >&2
    exit 1
fi
install -m 0644 "%{ffmpeg_lib_dir}/COPYING.LGPLv2.1" %{buildroot}%{_libdir}/windowbridge/lib/COPYING.LGPLv2.1
cp -p "%{ffmpeg_lib_dir}/COPYING.LGPLv2.1" COPYING.LGPLv2.1
%endif

sed -e 's|^Exec=.*|Exec=%{_bindir}/windowbridge-ui|' \
    -e 's|^Icon=.*|Icon=windowbridge|' \
    packaging/linux/windowbridge.desktop | tr -d '\r' \
    > %{buildroot}%{_datadir}/applications/windowbridge.desktop
chmod 0644 %{buildroot}%{_datadir}/applications/windowbridge.desktop
desktop-file-validate %{buildroot}%{_datadir}/applications/windowbridge.desktop

install -m 0644 packaging/linux/windowbridge.svg \
    %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/windowbridge.svg
install -m 0644 packaging/linux/windowbridge.service \
    %{buildroot}%{_userunitdir}/windowbridge.service

%files
%license LICENSE LICENSE-MIT LICENSE-APACHE THIRD-PARTY-NOTICES.txt packaging/linux/FFMPEG-LGPL-NOTICE.txt
%if %{with bundled_ffmpeg}
%license COPYING.LGPLv2.1
%endif
%doc README.md docs/USER_GUIDE.md packaging/PRIVACY.txt packaging/CHANGELOG.txt
%{_bindir}/windowbridge
%{_bindir}/windowbridge-ui
%dir %{_libdir}/windowbridge
%{_libdir}/windowbridge/windowbridge
%{_libdir}/windowbridge/windowbridge-ui
%if %{with bundled_ffmpeg}
%dir %{_libdir}/windowbridge/lib
%{_libdir}/windowbridge/lib/libavcodec.so.63
%{_libdir}/windowbridge/lib/libavutil.so.61
%{_libdir}/windowbridge/lib/COPYING.LGPLv2.1
%endif
%{_datadir}/applications/windowbridge.desktop
%{_datadir}/icons/hicolor/scalable/apps/windowbridge.svg
%{_userunitdir}/windowbridge.service

%changelog
* Sun Dec 27 2026 Timothy Bunce <AlluringCoffee@users.noreply.github.com> - 1.7.0-1
- WindowBridge 1.7.0: drag-to-return PiP, X11 drag reliability, isolated soak harness, and hardened CI/packaging.

* Sat Dec 26 2026 Timothy Bunce <AlluringCoffee@users.noreply.github.com> - 1.6.0-1
- Initial RPM package recipe for WindowBridge 1.6.0 with optional bundled LGPLv2.1 FFmpeg support.
