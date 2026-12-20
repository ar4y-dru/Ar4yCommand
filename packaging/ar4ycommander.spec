Name:           ar4ycommander
Version:        %{release_version}
Release:        1%{?dist}
Summary:        Native two-panel file manager for Linux
License:        MIT
URL:            https://github.com/ar4y-dru/Ar4yCommand
Source0:        %{name}-%{version}.tar.gz
BuildRequires:  cargo
BuildRequires:  gcc
BuildRequires:  gtk4-devel
BuildRequires:  vte291-gtk4-devel
BuildRequires:  libsecret-devel
BuildRequires:  make
BuildRequires:  pkgconf-pkg-config
Requires:       libarchive
Requires:       vte291-gtk4
Recommends:     gvfs
Recommends:     curl
Recommends:     bsdtar
%global debug_package %{nil}

%description
GTK file manager with two panels, queued file operations and search.

%prep
%autosetup

%build
make build

%install
make install PREFIX=%{_prefix} DESTDIR=%{buildroot}

%files
%license LICENSE
%doc README.md
%{_bindir}/ar4ycommander
%{_datadir}/applications/com.ar4y.Ar4yCommander.desktop
%{_datadir}/icons/hicolor/128x128/apps/com.ar4y.Ar4yCommander.png
%{_datadir}/metainfo/com.ar4y.Ar4yCommander.metainfo.xml
