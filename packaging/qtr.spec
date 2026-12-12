# Package the release binary and Web UI built by Task.
%global debug_package %{nil}
%global source_date_epoch_from_changelog 0

Name:           qtr
Version:        %{qtr_version}
Release:        1
Summary:        QEMU/libvirt VM manager
License:        MIT
Vendor:         qtr
ExclusiveArch:  x86_64
BuildRequires:  systemd-rpm-macros
Requires:       acl genisoimage iscsi-initiator-utils
Requires:       libvirt-client libvirt-daemon libvirt-daemon-config-network
Requires:       libvirt-daemon-driver-qemu libvirt-daemon-kvm libvirt-libs
Requires:       libosinfo osinfo-db openssh-clients polkit pykickstart
Requires:       qemu-img qemu-kvm shadow-utils systemd util-linux-core virt-install

%description
Manage QEMU/libvirt virtual machines through the qtr CLI, REST API and Web UI.

%install
cd "%{_sourcedir}"
install -Dm755 target/release/qtr "%{buildroot}%{_bindir}/qtr"
install -d "%{buildroot}%{_datadir}/qtr"
cp -a web/dist "%{buildroot}%{_datadir}/qtr/web"
install -Dm644 packaging/qtr.service "%{buildroot}%{_unitdir}/qtr.service"
install -Dm644 packaging/qtr.sysusers.conf "%{buildroot}%{_sysusersdir}/qtr.conf"
install -Dm644 packaging/qtr.tmpfiles.conf "%{buildroot}%{_tmpfilesdir}/qtr.conf"

%post
set -eu
systemd-sysusers %{_sysusersdir}/qtr.conf
systemd-tmpfiles --create %{_tmpfilesdir}/qtr.conf
systemctl daemon-reload || :
systemctl preset qtr.service || :

%postun
systemctl daemon-reload || :

%files
%{_bindir}/qtr
%{_datadir}/qtr
%{_unitdir}/qtr.service
%{_sysusersdir}/qtr.conf
%{_tmpfilesdir}/qtr.conf
