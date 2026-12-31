#!/bin/bash
# Compiles the SELinux policy of the RPM against the policy of this distribution, links the
# two, and checks what the result allows and refuses.
#
#   check-policy.sh
#
# It installs packages and changes the policy store, without loading the result in the
# kernel: run it as root in a throwaway container of Fedora or of an Enterprise Linux.
#
#   docker run --rm -v "$PWD:/src:ro" fedora:45 /src/os-build/selinux/check-policy.sh
set -euo pipefail

sources=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=/dev/null
. /etc/os-release
echo "== $PRETTY_NAME"
dnf -y -q install make selinux-policy-devel selinux-policy-targeted setools-console > /tmp/dnf.log 2>&1 || {
  cat /tmp/dnf.log
  exit 1
}
rpm -q selinux-policy-targeted

build=$(mktemp -d)
cp "$sources"/sozu.te "$sources"/sozu.fc "$build"
make -C "$build" -f /usr/share/selinux/devel/Makefile sozu.pp
# `expand-check` applies the `neverallow` rules of the distribution, which semodule leaves
# out by default.
sed -i '/^expand-check/d' /etc/selinux/semanage.conf
echo 'expand-check = 1' >> /etc/selinux/semanage.conf
semodule -n -s targeted -X 200 -i "$build/sozu.pp"
# shellcheck disable=SC2012 # the names are policy.<number>
policy=$(ls /etc/selinux/targeted/policy/policy.* | sort -V | tail -n 1)

failures=0
# rules <source> <target> <class> <permission>: the matching rules, conditions included
rules() {
  sesearch -A -s "$1" -t "$2" -c "$3" -p "$4" "$policy"
}
allows() {
  if [ -z "$(rules "$@")" ]; then
    echo "FAIL: refused, and must be allowed: $*"
    failures=$((failures + 1))
  fi
}
refuses() {
  local found
  found=$(rules "$@")
  if [ -n "$found" ]; then
    printf 'FAIL: allowed, and must be refused: %s\n%s\n' "$*" "$found"
    failures=$((failures + 1))
  fi
}
# only_with <boolean> <default>: every matching rule depends on this boolean
only_with() {
  local boolean=$1 default=$2 found
  shift 2
  found=$(rules "$@")
  if [ -z "$found" ] || grep -qvF "[ $boolean ]:True" <<< "$found"; then
    printf 'FAIL: must depend on %s: %s\n%s\n' "$boolean" "$*" "$found"
    failures=$((failures + 1))
  fi
  if ! grep -q "bool $boolean $default;" <<< "$(seinfo --bool="$boolean" -x "$policy")"; then
    echo "FAIL: $boolean must be $default by default"
    failures=$((failures + 1))
  fi
}

# The service has a domain of its own, confined.
allows init_t sozu_exec_t file execute
allows init_t sozu_t process transition
allows init_t sozu_t process2 nnp_transition
if grep -qw sozu_t <<< "$(seinfo --permissive -x "$policy")"; then
  echo "FAIL: sozu_t is permissive"
  failures=$((failures + 1))
fi

# Ports: every one for the backends, those of HTTP for the listeners.
allows sozu_t http_port_t tcp_socket name_bind
allows sozu_t http_port_t udp_socket name_bind
only_with sozu_connect_any true sozu_t postgresql_port_t tcp_socket name_connect
only_with sozu_bind_any false sozu_t postgresql_port_t tcp_socket name_bind
only_with sozu_bind_any false sozu_t dns_port_t udp_socket name_bind

# /proc/<pid> of the users holds their environment.
only_with sozu_read_user_processes false sozu_t unconfined_t file read

# Files.
allows sozu_t sozu_var_lib_t file rename
allows sozu_t cert_t file read
allows sozu_t sysfs_t file read
refuses sozu_t cert_t file write
refuses sozu_t etc_t file write
refuses sozu_t shadow_t file read
refuses sozu_t user_home_t file read
refuses sozu_t ssh_home_t file read
refuses sozu_t shell_exec_t file execute
refuses sozu_t bin_t file write

# The only capability is the one for the ports below 1024.
capabilities=$(sesearch -A -s sozu_t -t sozu_t -c capability "$policy")
if [ "$capabilities" != "allow sozu_t sozu_t:capability net_bind_service;" ]; then
  printf 'FAIL: capabilities other than net_bind_service:\n%s\n' "$capabilities"
  failures=$((failures + 1))
fi

# A hot upgrade from an RPM up to 2.3.8, which ran in `init_t`.
allows sozu_t init_t tcp_socket accept
allows sozu_t init_t udp_socket read
allows sozu_t init_tmp_t file read
allows init_t sozu_var_lib_t file rename
allows init_t sozu_log_t file append

# Labels. The script is that of the RPM macros, where the distribution has /run in place of
# /var/run.
if [ -x /usr/libexec/selinux/varrun-convert.sh ]; then
  /usr/libexec/selinux/varrun-convert.sh targeted
fi
# labelled <type> <path>
labelled() {
  local found
  found=$(matchpathcon -n "$2")
  if [ "$(cut -d: -f3 <<< "$found")" != "$1" ]; then
    echo "FAIL: $2 must be $1: $found"
    failures=$((failures + 1))
  fi
}
labelled sozu_exec_t /usr/bin/sozu
labelled sozu_unit_file_t /usr/lib/systemd/system/sozu@.service
labelled sozu_var_lib_t /var/lib/sozu/state.json
labelled sozu_var_run_t /run/sozu/sozu.pid
labelled sozu_var_run_t /run/sozu-edge/sozu.pid
labelled sozu_log_t /var/log/sozu/audit.log
labelled sozu_log_t /var/log/sozu-access.log
labelled var_log_t /var/log/messages.sozu
labelled etc_t /etc/sozu/config.toml

if [ "$failures" -ne 0 ]; then
  echo "$failures check(s) failed"
  exit 1
fi
echo "the policy compiles, links and holds"
