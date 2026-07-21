# RPM spec for pathview (Fedora / RHEL / COPR).
#
# This builds pathview from source with cargo. Fetching crates requires network
# access at build time: on COPR, enable "Internet access during the build" for
# the project; a local `rpmbuild` works as-is. (For official Fedora, which
# builds fully offline, regenerate with `rust2rpm` to vendor dependencies.)
#
# Quick COPR flow:
#   copr-cli create pathview --chroot fedora-rawhide-x86_64 --enable-net on
#   copr-cli build pathview pathview-0.1.0-1.src.rpm

# Rust release binaries are stripped, so there is no separate debuginfo package.
%global debug_package %{nil}

Name:           pathview
Version:        0.1.0
Release:        1%{?dist}
Summary:        Modern, fast, beautiful traceroute replacement

License:        MIT OR Apache-2.0
URL:            https://github.com/KevinWeiss1995/pathview
Source0:        %{url}/archive/refs/tags/v%{version}/%{name}-%{version}.tar.gz

BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  gcc

%description
pathview is a modern traceroute replacement. A concurrent, asynchronous engine
maps the whole path in a fraction of a second; hops are tagged into a
human-readable journey (Home -> ISP -> Backbone -> Target) and enriched with
GeoIP, ASN, ISP, and location data alongside dense engineer-facing columns
(min/avg/max latency, jitter, packet loss). An opt-in --map flag renders an
interactive Leaflet route map, opening a browser locally or saving the file
over SSH.

%prep
%autosetup -n %{name}-%{version}

%build
cargo build --release --locked

%install
install -Dpm 0755 target/release/%{name} %{buildroot}%{_bindir}/%{name}
install -Dpm 0644 docs/%{name}.1 %{buildroot}%{_mandir}/man1/%{name}.1

%files
%license LICENSE-MIT LICENSE-APACHE
%doc README.md
%{_bindir}/%{name}
%{_mandir}/man1/%{name}.1*

%changelog
* Tue Jul 21 2026 Kweiss <kjweiss1995@gmail.com> - 0.1.0-1
- Initial package.
