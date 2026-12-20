Name:           ar4ycommander
Version:        %{release_version}
Release:        1.%{suse_id}
Summary:        Native two-panel file manager for Linux
License:        MIT
URL:            https://github.com/ar4y-dru/Ar4yCommand
Requires:       libarchive13
Requires:       libvte-2_91-0
%global debug_package %{nil}

%description
Two-panel GTK file manager with queued operations and network access.

%install
make -C "%{project_dir}" install PREFIX=/usr DESTDIR="%{buildroot}"
install -Dm644 "%{project_dir}/LICENSE" "%{buildroot}/usr/share/licenses/ar4ycommander/LICENSE"

%files
%license /usr/share/licenses/ar4ycommander/LICENSE
%{_bindir}/ar4ycommander
%{_datadir}/applications/com.ar4y.Ar4yCommander.desktop
%{_datadir}/icons/hicolor/128x128/apps/com.ar4y.Ar4yCommander.png
%{_datadir}/metainfo/com.ar4y.Ar4yCommander.metainfo.xml
