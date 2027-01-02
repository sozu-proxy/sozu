%global	sozu_user	sozu
%global	selinuxtype	targeted

Summary:	A lightweight, fast, always-up reverse proxy server.
Name:		sozu
Version:	2.3.8
Release:	1%{?dist}
Epoch:		1
License:	AGPL-3.0
Group:		System Environment/Daemons
URL:		https://github.com/sozu-proxy/sozu

Source0:	https://github.com/sozu-proxy/sozu/archive/%{version}.tar.gz

BuildRequires: m4
BuildRequires: selinux-policy-devel
BuildRequires: systemd
BuildRequires: protobuf
# The `rust-version` of Cargo.toml.
BuildRequires: rust >= 1.98.0
BuildRequires: cargo
BuildRequires: protobuf-compiler
BuildRequires: gcc
BuildRequires: python3

# Crypto provider for rustls. Exactly one must be enabled:
#   crypto_aws_lc_rs - aws-lc-rs (spec default; C compiler: aws-lc-sys builds
#                      a non-FIPS AWS-LC with the cc crate, cmake only a
#                      fallback it does not take here)
#   crypto_ring      - ring (C compiler)
#   crypto_openssl   - OpenSSL via rustls-openssl (needs openssl-devel)
# A ring package: rpmbuild --without crypto_aws_lc_rs --with crypto_ring
%bcond crypto_aws_lc_rs 1
%bcond crypto_ring 0
%bcond crypto_openssl 0

# Every enabled bcond runs its own `cargo build` into the same
# target/release/sozu, so a second one would silently replace the first.
%if %{with crypto_aws_lc_rs} + %{with crypto_ring} + %{with crypto_openssl} != 1
%{error:enable exactly one of crypto_aws_lc_rs, crypto_ring, crypto_openssl}
%endif

BuildRoot:	%{_tmppath}/%{name}-%{version}-%{release}-root

Requires:	(%{name}-selinux = %{epoch}:%{version}-%{release} if selinux-policy-%{selinuxtype})

%description
%{summary}

%package selinux
Summary:	The SELinux policy of Sōzu
BuildArch:	noarch
%{?selinux_requires}

%description selinux
Confines the service of Sōzu to a domain of its own, `sozu_t`.

%prep
%setup -n %{name}-%{version}

%build
# Build the vendored AWS-LC of the locked aws-lc-sys (or aws-lc-fips-sys)
# rather than a system AWS-LC that OPENSSL_DIR or pkg-config would expose.
export AWS_LC_SYS_USE_SYSTEM=0
export AWS_LC_FIPS_SYS_USE_SYSTEM=0
# The same for the zlib of the locked libz-sys, which the Pulsar commands need.
export LIBZ_SYS_STATIC=1
# `-p sozu`: built with the other default members, `sozu-lib` would carry the
# test hooks that `sozu-e2e` turns on.
# The connector and exporter commands link aws-lc-rs, so only the package that
# has it as its provider gets them.
# After each build, the texts of what the binary links, from the same features.
%if %{with crypto_aws_lc_rs}
cargo build -p sozu --release --locked --no-default-features --features jemallocator,simd,crypto-aws-lc-rs,connector-pki,connector-pulsar,exporter-prometheus,exporter-pulsar
python3 os-build/third_party_licenses.py --features jemallocator,simd,crypto-aws-lc-rs,connector-pki,connector-pulsar,exporter-prometheus,exporter-pulsar --output target/THIRD-PARTY-LICENSES.txt
%endif
%if %{with crypto_ring}
cargo build -p sozu --release --locked --no-default-features --features jemallocator,simd,crypto-ring
python3 os-build/third_party_licenses.py --features jemallocator,simd,crypto-ring --output target/THIRD-PARTY-LICENSES.txt
%endif
%if %{with crypto_openssl}
cargo build -p sozu --release --locked --no-default-features --features jemallocator,simd,crypto-openssl
python3 os-build/third_party_licenses.py --features jemallocator,simd,crypto-openssl --output target/THIRD-PARTY-LICENSES.txt
%endif

# The SELinux policy, against the one of the distribution.
make -C os-build/selinux -f %{_datadir}/selinux/devel/Makefile %{name}.pp
bzip2 -9 os-build/selinux/%{name}.pp

%install
rm -rf %{buildroot}

# service config file
mkdir -p %{buildroot}%{_sysconfdir}/%{name} %{buildroot}%{_unitdir}/
cp os-build/config.toml %{buildroot}%{_sysconfdir}/%{name}/config.toml
cp os-build/systemd/%{name}.service %{buildroot}%{_unitdir}/%{name}.service
cp os-build/systemd/%{name}@.service %{buildroot}%{_unitdir}/%{name}@.service

#service binary file
mkdir -p %{buildroot}%{_bindir}/
cp -p target/release/%{name} %{buildroot}%{_bindir}/

# server assets. No certificate and no key: those of the source tree are test
# fixtures, and their private keys are public.
mkdir -p %{buildroot}%{_datadir}/%{name}/html
cp -p crates/command/assets/custom_404.html %{buildroot}%{_datadir}/%{name}/html/404.html
cp -p crates/command/assets/custom_503.html %{buildroot}%{_datadir}/%{name}/html/503.html

# Directory of the saved state. The package owns `state.json` as `%%ghost`, and has no
# content for it: with a content, each upgrade puts an empty file over what Sōzu saved.
mkdir -p %{buildroot}%{_sharedstatedir}/%{name}
touch %{buildroot}%{_sharedstatedir}/%{name}/state.json

# selinux
install -D -m 644 os-build/selinux/%{name}.pp.bz2 %{buildroot}%{_datadir}/selinux/packages/%{selinuxtype}/%{name}.pp.bz2
install -D -m 755 os-build/selinux/check-ports.sh %{buildroot}%{_libexecdir}/%{name}/check-ports

# runtime directory
mkdir -p %{buildroot}%{_rundir}/%{name}

# Install license and documentation
install -d %{buildroot}%{_licensedir}/%{name}
install -m 644 LICENSE %{buildroot}%{_licensedir}/%{name}/LICENSE
install -m 644 crates/command/LICENSE-LGPL3 %{buildroot}%{_licensedir}/%{name}/LICENSE-LGPL3
install -m 644 target/THIRD-PARTY-LICENSES.txt %{buildroot}%{_licensedir}/%{name}/THIRD-PARTY-LICENSES.txt

install -d %{buildroot}%{_docdir}/%{name}
install -m 644 README.md %{buildroot}%{_docdir}/%{name}/
install -m 644 CHANGELOG.md %{buildroot}%{_docdir}/%{name}/
install -m 644 CONTRIBUTING.md %{buildroot}%{_docdir}/%{name}/
install -m 644 RELEASE.md %{buildroot}%{_docdir}/%{name}/
install -d %{buildroot}%{_docdir}/%{name}/doc
install -m 644 doc/architecture.md %{buildroot}%{_docdir}/%{name}/doc
install -m 644 doc/configure.md %{buildroot}%{_docdir}/%{name}/doc
install -m 644 doc/configure_cli.md %{buildroot}%{_docdir}/%{name}/doc
install -m 644 doc/debugging_strategies.md %{buildroot}%{_docdir}/%{name}/doc
install -m 644 doc/design_motivation.md %{buildroot}%{_docdir}/%{name}/doc
install -m 644 doc/getting_started.md %{buildroot}%{_docdir}/%{name}/doc
install -m 644 doc/how_to_use.md %{buildroot}%{_docdir}/%{name}/doc
install -m 644 doc/lexicon.md %{buildroot}%{_docdir}/%{name}/doc
install -m 644 doc/lifetime_of_a_session.md %{buildroot}%{_docdir}/%{name}/doc
install -m 644 doc/recipes.md %{buildroot}%{_docdir}/%{name}/doc
install -m 644 doc/README.md %{buildroot}%{_docdir}/%{name}/doc
install -m 644 doc/tools_libraries.md %{buildroot}%{_docdir}/%{name}/doc
install -m 644 doc/why_you_should_use.md %{buildroot}%{_docdir}/%{name}/doc

%clean
rm -rf %{buildroot}

%post
# The RPMs up to 2.3.8 left the saved state readable by every account, and it can hold
# private keys. rpm does not change the mode of a `%%ghost` that is already there.
state=%{_sharedstatedir}/%{name}/state.json
if [ -f "$state" ] && [ ! -L "$state" ] && [ -O "$state" ]; then
  chmod 0600 "$state"
fi
%systemd_post %{name}.service

%preun
# A removal stops the units. An upgrade of the package does not: it is `sozu upgrade`
# that replaces the running processes without a cut.
%systemd_preun %{name}.service
if [ $1 -eq 0 ]; then
  systemctl --no-reload disable '%{name}@.service' || :
  [ ! -d /run/systemd/system ] || systemctl stop '%{name}@*.service' || :
fi

%pre selinux
%selinux_relabel_pre -s %{selinuxtype}

%post selinux
# The RPMs up to 2.3.8 loaded a module of the same name with `semodule -i`, whose priority
# (400) is above that of a package (200): it would hide this one.
old_module=no
if semodule -lfull 2>/dev/null | grep -Eq '^400 +%{name} '; then
  old_module=yes
  semodule -n -X 400 -r %{name} ||
    echo 'ERROR: the SELinux module of the earlier RPM is still there and hides the new one: run `semodule -X 400 -r %{name}`' >&2
fi
%selinux_modules_install -s %{selinuxtype} %{_datadir}/selinux/packages/%{selinuxtype}/%{name}.pp.bz2
# That module had a boolean of the same name, off and without effect. The kernel keeps the
# value of a boolean when a policy is loaded, so the new default would wait for a reboot.
if [ $old_module = yes ] && selinuxenabled; then
  setsebool sozu_connect_any on || :
fi

%postun selinux
if [ $1 -eq 0 ]; then
  %selinux_modules_uninstall -s %{selinuxtype} %{name}
fi

%posttrans selinux
%selinux_relabel_post -s %{selinuxtype}
%{_libexecdir}/%{name}/check-ports || :

%files selinux
%dir %{_libexecdir}/%{name}
%{_libexecdir}/%{name}/check-ports
%{_datadir}/selinux/packages/%{selinuxtype}/%{name}.pp.bz2
%ghost %verify(not md5 size mode mtime) %{_sharedstatedir}/selinux/%{selinuxtype}/active/modules/200/%{name}

%files
%defattr(-,root,root,-)
%config(noreplace) %{_sysconfdir}/%{name}/config.toml
%{_bindir}/%{name}
%{_rundir}/%{name}
%dir %{_sharedstatedir}/%{name}
%ghost %config(noreplace) %attr(0600,root,root) %{_sharedstatedir}/%{name}/state.json
%{_datadir}/%{name}
%{_unitdir}/%{name}.service
%{_unitdir}/%{name}@.service

%doc
%doc %{_docdir}/%{name}/README.md
%doc %{_docdir}/%{name}/CHANGELOG.md
%doc %{_docdir}/%{name}/CONTRIBUTING.md
%doc %{_docdir}/%{name}/RELEASE.md
%doc %{_docdir}/%{name}/doc/architecture.md
%doc %{_docdir}/%{name}/doc/configure.md
%doc %{_docdir}/%{name}/doc/configure_cli.md
%doc %{_docdir}/%{name}/doc/debugging_strategies.md
%doc %{_docdir}/%{name}/doc/design_motivation.md
%doc %{_docdir}/%{name}/doc/getting_started.md
%doc %{_docdir}/%{name}/doc/how_to_use.md
%doc %{_docdir}/%{name}/doc/lexicon.md
%doc %{_docdir}/%{name}/doc/lifetime_of_a_session.md
%doc %{_docdir}/%{name}/doc/recipes.md
%doc %{_docdir}/%{name}/doc/README.md
%doc %{_docdir}/%{name}/doc/tools_libraries.md
%doc %{_docdir}/%{name}/doc/why_you_should_use.md

%license %{_licensedir}/%{name}/LICENSE
%license %{_licensedir}/%{name}/LICENSE-LGPL3
%license %{_licensedir}/%{name}/THIRD-PARTY-LICENSES.txt

%changelog
* Wed Oct 29 2025 Florentin Dubois <florentin.dubois@clever-cloud.com>
- release: v1.1.0
* Thu Dec 05 2024 Eloi Démolis <eloi.demolis@clever-cloud.com>
- release 1.0.6
* Mon Oct 14 2024 Florentin Dubois <florentin.dubois@clever-cloud.com>
- release 1.0.5
* Thu Jul 25 2024 Emmanuel Bosquet <bjokac@gmail.com>
- release 1.0.4
* Wed Jul 17 2024 Emmanuel Bosquet <bjokac@gmail.com>
- release 1.0.3
* Wed May 29 2024 Florentin Dubois <florentin.dubois@clever-cloud.com>
- release 1.0.1
* Tue Apr 16 2024 Florentin Dubois <florentin.dubois@clever-cloud.com>
- release 1.0.0
* Fri Apr 05 2024 Florentin Dubois <florentin.dubois@clever-cloud.com>
- release 1.0.0-rc.2
* Tue Mar 19 2024 Florentin Dubois <florentin.dubois@clever-cloud.com>
- release 1.0.0-rc.1
* Wed Aug 09 2023 Florentin Dubois <florentin.dubois@clever-cloud.com>
- release 0.15.3
* Tue Jul 11 2023 Florentin Dubois <florentin.dubois@clever-cloud.com>
- release 0.15.1
* Mon May 22 2023 Florentin Dubois <florentin.dubois@clever-cloud.com>
- release 0.14.3
* Mon Jan 23 2023 Florentin Dubois <florentin.dubois@clever-cloud.com>
- Update packaging
* Sat Jul 31 2021 Igal Alkon <igal.alkon@versatile.ai>
- 0.13.0-1
* Mon May 15 2017 Philip Woolford <woolford.philip@gmail.com>
- 0.1-1
