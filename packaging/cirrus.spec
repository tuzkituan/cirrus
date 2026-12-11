# Packs the prebuilt tree from scripts/package.sh; nothing is compiled here.
Name:           cirrus
Version:        %{_version}
Release:        1%{?dist}
Summary:        Two-way Google Drive sync for GNOME
License:        MIT
URL:            https://github.com/tuzkituan/cirrus
Requires:       gtk4 >= 4.12
Requires:       libadwaita >= 1.6
Requires:       rclone

%global debug_package %{nil}
%global __strip /bin/true

%description
Cirrus keeps a local folder and your Google Drive in step in both directions,
like the Windows Drive app in mirror mode, using rclone. It runs in the
background with a top bar icon and has a GTK 4 and libadwaita interface.

%install
cp -a %{_stage}/. %{buildroot}/

%files
%license /usr/share/licenses/cirrus/LICENSE
/usr/bin/cirrus
/usr/share/applications/io.github.tuzkituan.cirrus.desktop
/usr/share/icons/hicolor/scalable/apps/io.github.tuzkituan.cirrus.svg

%changelog
* Fri Dec 11 2026 Tuan Nguyen <tuannguyenitpy@gmail.com> - 0.1.0-1
- First release
