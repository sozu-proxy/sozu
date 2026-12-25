#!/usr/bin/env bash
# Runs the packaged sozu.service with the opt-in hardening drop-in
# (hardening.conf, beside this file) under a real systemd, and checks what the
# drop-in claims; then one instance of the packaged sozu@.service template
# under the same drop-in, through a main process upgrade.
#
#   sudo os-build/systemd/test-hardening.sh target/release/sozu
#
# THROWAWAY MACHINES ONLY, such as a CI VM. The script installs Sōzu
# system-wide: the binary, /etc/sozu, the two units, the drop-in and the
# `sozu` account. It refuses to start when one of them is already there, and removes
# all of them when it exits. Sōzu listens on loopback addresses only.
#
# The scenario runs twice: with the drop-in as shipped, then with
# `SystemCallErrorNumber=` removed. In the second pass the kernel kills a
# process on any system call outside `@system-service` instead of returning
# EPERM, which Sōzu could absorb in silence. A system call new to Sōzu's
# default build then fails this test, not a hardened deployment.
#
# Each pass checks, in order:
#   - systemd accepts every line of the drop-in (it logs and ignores a
#     misspelt directive);
#   - the unit starts, and exactly three processes belong to it: the main
#     process and its two workers;
#   - each one runs as `sozu`, with CAP_NET_BIND_SERVICE as its whole
#     inheritable, permitted, effective, bounding and ambient set, with
#     no_new_privs set and a seccomp filter loaded;
#   - HTTP on port 81, and HTTPS on port 444 over HTTP/1.1 and HTTP/2, answer
#     200 through a backend, on ports only the capability opens;
#   - the runtime, state and log directories, the command socket and the
#     access log belong to `sozu` with the modes the recipe documents;
#   - root still drives Sōzu through the command socket, `state save` writes
#     under /var/lib/sozu and is refused, read-only, under /etc/sozu;
#   - `systemctl reload` applies what changed in the configuration file, and
#     fails on a file that does not load, without stopping the unit;
#   - a worker upgrade and a main process upgrade succeed, and the processes
#     they start hold exactly the same credentials; after the main upgrade
#     the unit is `active` again, not left `reloading`;
#   - a listener added at run time binds port 82;
#   - systemd never restarted the unit, and its journal has no trace of a
#     killed or panicked process;
#   - `systemctl restart` and `systemctl stop` succeed, and /run/sozu is gone.
#
# A third pass starts the instance `alt` of sozu@.service, with the drop-in as
# shipped and its PID file at the unit's `PIDFile=`, in the instance's own
# runtime directory, and checks that it answers on port 83, that a main
# process upgrade leaves it `active` under the new main process, and that
# `systemctl stop` removes /run/sozu-alt. On a main upgrade the main process
# systemd knows exits, and systemd reads `PIDFile=` to find the new one: when
# it cannot, it stops the whole instance.
#
# TO SEE THIS RED, delete one line of hardening.conf and run again:
#   User=                   Uid 0 in the credentials check
#   AmbientCapabilities=    empty capability sets in the same check
#   CapabilityBoundingSet=  a bounding set that is not limited to one bit
#   NoNewPrivileges=        NoNewPrivs 0
#   UMask=                  a PID file readable by everyone
#   RuntimeDirectoryMode=, StateDirectoryMode=, LogsDirectoryMode=
#                           a directory everyone can list
#   ProtectSystem=          `state save` under /etc/sozu is refused for lack
#                           of permission, no longer as read-only
#   PrivateTmp=, StateDirectory=, LogsDirectory=
#                           the unit does not start
# or misspell a directive (systemd names the line), or add
# `SystemCallFilter=~statx` below the filter: the first pass still succeeds,
# the failure being tolerated, and the second one fails. Point `PIDFile=` of
# sozu@.service outside /run/sozu-%i (`/run/sozu/sozu-%i.pid`, as it was):
# the third pass fails.
#
# The remaining directives take away what Sōzu never asks for (ProtectHome=,
# PrivateDevices=, ProtectKernel*=, ProtectControlGroups=, ProtectClock=,
# ProtectHostname=, Restrict*=, LockPersonality=, MemoryDenyWriteExecute=,
# SystemCallArchitectures=). They have no check of their own: the test shows
# that systemd parses them and that Sōzu works under them.

set -euo pipefail

readonly HTTP_PORT=81 HTTPS_PORT=444 RUNTIME_PORT=82 INSTANCE_PORT=83 BACKEND_PORT=18080
readonly HOSTNAME_UNDER_TEST=lolcatho.st
readonly UNIT=sozu.service
readonly BACKEND_UNIT=sozu-hardening-test-backend.service
readonly DROP_IN_DIR=/etc/systemd/system/sozu.service.d
readonly CONFIG=/etc/sozu/config.toml
readonly INSTANCE=alt
readonly INSTANCE_UNIT="sozu@$INSTANCE.service"
readonly TEMPLATE_DROP_IN_DIR=/etc/systemd/system/sozu@.service.d
readonly INSTANCE_CONFIG="/etc/sozu/$INSTANCE.toml"
# CAP_NET_BIND_SERVICE is capability number 10: bit 10, and no other.
readonly ONLY_NET_BIND_SERVICE=0000000000000400

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
readonly here repo

installed=no
created_user=no
workdir=""
pass=""

say() { printf '%s\n' "$*"; }
fail() {
  printf 'FAIL%s: %s\n' "${pass:+ [$pass]}" "$*" >&2
  exit 1
}

cleanup() {
  local status=$?
  set +e
  if [ "$installed" = yes ]; then
    if [ "$status" -ne 0 ]; then
      say "---- last journal lines of $UNIT and $INSTANCE_UNIT ----" >&2
      journalctl -u "$UNIT" -u "$INSTANCE_UNIT" --no-pager -n 60 >&2
    fi
    systemctl stop "$UNIT" "$INSTANCE_UNIT" "$BACKEND_UNIT" 2>/dev/null
    systemctl reset-failed "$UNIT" "$INSTANCE_UNIT" "$BACKEND_UNIT" 2>/dev/null
    rm -rf "/etc/systemd/system/$UNIT" "$DROP_IN_DIR" /etc/systemd/system/sozu@.service \
      "$TEMPLATE_DROP_IN_DIR" /etc/sozu /usr/bin/sozu /var/lib/sozu /var/log/sozu \
      /usr/lib/sysusers.d/sozu.conf
    [ "$created_user" = yes ] && userdel sozu
    systemctl daemon-reload
  fi
  [ -n "$workdir" ] && rm -rf "$workdir"
  exit "$status"
}
trap cleanup EXIT

# Runs "$@" until it succeeds, for at most $2 seconds.
wait_until() {
  local what="$1" seconds="$2" deadline
  shift 2
  deadline=$((SECONDS + seconds))
  until "$@"; do
    [ "$SECONDS" -lt "$deadline" ] || fail "timed out after ${seconds}s waiting for $what"
    sleep 0.2
  done
}

port_is_open() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }

# Prints "<status code> <HTTP version>" for one request, "000 0" on failure.
request() { curl --silent --output /dev/null --noproxy '*' --max-time 5 --write-out '%{http_code} %{http_version}' "$@" || true; }
http_request() { request --header "Host: $HOSTNAME_UNDER_TEST" "http://127.0.0.1:$1/"; }
https_request() { request --insecure "$1" --resolve "$HOSTNAME_UNDER_TEST:$HTTPS_PORT:127.0.0.1" "https://$HOSTNAME_UNDER_TEST:$HTTPS_PORT/"; }

http_answers() { [ "$(http_request "$1")" = "200 1.1" ]; }
check_traffic() {
  local when="$1" got
  wait_until "HTTP 200 on port $HTTP_PORT ($when)" 10 http_answers "$HTTP_PORT"
  got="$(https_request --http1.1)"
  [ "$got" = "200 1.1" ] || fail "$when: HTTPS over HTTP/1.1 on port $HTTPS_PORT answered '$got', expected '200 1.1'"
  got="$(https_request --http2)"
  [ "$got" = "200 2" ] || fail "$when: HTTPS over HTTP/2 on port $HTTPS_PORT answered '$got', expected '200 2'"
}

main_pid() { systemctl show --property MainPID --value "${1:-$UNIT}"; }

# Every process of the unit, from its control group: the main process and its
# workers, whoever their parent is.
unit_pids() {
  local group
  group="$(systemctl show --property ControlGroup --value "$UNIT")"
  [ -n "$group" ] || return 1
  cat "/sys/fs/cgroup$group/cgroup.procs"
}

# The value of one field of /proc/<pid>/status, blanks squeezed.
status_field() { awk -v key="$2:" '$1 == key { $1 = ""; sub(/^ /, ""); print }' "/proc/$1/status" 2>/dev/null; }

# Settled: the unit holds its main process and two workers that are children
# of that main process, and nothing else. During an upgrade the processes being
# replaced are still there, and after a main upgrade the old workers no longer
# have the main process as their parent: neither state counts.
unit_is_settled() {
  local main pid pids workers=0
  main="$(main_pid)"
  pids="$(unit_pids)" || return 1
  [ "$(wc -l <<<"$pids")" -eq 3 ] || return 1
  grep -qx "$main" <<<"$pids" || return 1
  for pid in $pids; do
    [ "$pid" = "$main" ] && continue
    [ "$(status_field "$pid" PPid)" = "$main" ] || return 1
    workers=$((workers + 1))
  done
  [ "$workers" -eq 2 ]
}

expect_field() {
  local when="$1" pid="$2" field="$3" expected="$4" got
  got="$(status_field "$pid" "$field")" || fail "$when: pid $pid left the unit while it was being checked"
  [ "$got" = "$expected" ] || fail "$when: pid $pid ($(tr '\0' ' ' <"/proc/$pid/cmdline" | cut -c1-40)) has $field '$got', expected '$expected'"
}

# A main process and two workers, each with the credentials the drop-in
# promises and nothing more.
check_processes() {
  local when="$1" uid gid pid field
  uid="$(id -u sozu)"
  gid="$(id -g sozu)"
  [ "$uid" -ne 0 ] || fail "the sozu account is root"
  wait_until "a main process and its two workers, alone in $UNIT ($when)" 20 unit_is_settled
  for pid in $(unit_pids); do
    expect_field "$when" "$pid" Uid "$uid $uid $uid $uid"
    expect_field "$when" "$pid" Gid "$gid $gid $gid $gid"
    expect_field "$when" "$pid" Groups "$gid"
    for field in CapInh CapPrm CapEff CapBnd CapAmb; do
      expect_field "$when" "$pid" "$field" "$ONLY_NET_BIND_SERVICE"
    done
    expect_field "$when" "$pid" NoNewPrivs 1
    expect_field "$when" "$pid" Seccomp 2
  done
}

expect_owner_and_mode() {
  local path="$1" expected="$2" got
  got="$(stat --format '%U:%G %a' "$path" 2>&1)" || fail "$path: $got"
  [ "$got" = "$expected" ] || fail "$path is '$got', expected '$expected'"
}

sozu_cli() { /usr/bin/sozu --config "$CONFIG" "$@"; }

scenario() {
  local started before after saved outside refusal restarts suspicious state error_number clusters
  pass="$1"
  say "== pass '$pass'"

  mkdir -p "$DROP_IN_DIR"
  if [ "$pass" = kill ]; then
    grep -v '^SystemCallErrorNumber=' "$here/hardening.conf" >"$DROP_IN_DIR/hardening.conf"
    ! grep -q '^SystemCallErrorNumber=' "$DROP_IN_DIR/hardening.conf" || fail "the kill pass still names an error number"
  else
    install -m 0644 "$here/hardening.conf" "$DROP_IN_DIR/hardening.conf"
    grep -q '^SystemCallErrorNumber=EPERM$' "$DROP_IN_DIR/hardening.conf" || fail "hardening.conf no longer returns EPERM: update the kill pass"
  fi
  grep -q '^SystemCallFilter=@system-service$' "$DROP_IN_DIR/hardening.conf" || fail "hardening.conf has no SystemCallFilter=@system-service line"
  systemctl daemon-reload
  # systemd names the file and the line of anything it ignores in a drop-in.
  if systemd-analyze verify "/etc/systemd/system/$UNIT" 2>&1 | grep -F "$DROP_IN_DIR/"; then
    fail "systemd does not accept the drop-in as written (lines above)"
  fi
  # The pass runs in the mode its name says: errno 1 is EPERM. What systemd
  # reports when the kernel is to kill depends on its version, and is never 1.
  error_number="$(systemctl show --property SystemCallErrorNumber --value "$UNIT")"
  if [ "$pass" = kill ]; then
    [ "$error_number" != 1 ] || fail "the system call filter still returns EPERM, it should kill"
  else
    [ "$error_number" = 1 ] || fail "the system call filter reports errno '$error_number', expected 1 (EPERM)"
    say "   $(systemd-analyze security "$UNIT" --no-pager 2>/dev/null | tail -n 1)"
  fi

  started="$(date '+%Y-%m-%d %H:%M:%S')"
  systemctl start "$UNIT" || fail "systemctl start failed"
  [ "$(systemctl is-active "$UNIT")" = active ] || fail "the unit is not active after start"
  check_processes "after start"
  check_traffic "after start"
  say "   started: three processes as sozu, ports $HTTP_PORT and $HTTPS_PORT answer"

  expect_owner_and_mode /run/sozu "sozu:sozu 750"
  expect_owner_and_mode /run/sozu/sozu.sock "sozu:sozu 600"
  expect_owner_and_mode /run/sozu/sozu.pid "sozu:sozu 600"
  expect_owner_and_mode /var/lib/sozu "sozu:sozu 700"
  expect_owner_and_mode /var/log/sozu "sozu:sozu 750"
  expect_owner_and_mode /var/log/sozu/access.log "sozu:sozu 600"

  # The operator's side: root, outside the sandbox, through the command socket.
  sozu_cli status >/dev/null || fail "'sozu status' as root failed"
  saved=/var/lib/sozu/saved-by-test.json
  sozu_cli state save --file "$saved" >/dev/null || fail "'sozu state save' under /var/lib/sozu failed"
  expect_owner_and_mode "$saved" "sozu:sozu 600"
  outside=/etc/sozu/saved-by-test.json
  if refusal="$(sozu_cli state save --file "$outside" 2>&1)"; then
    fail "'sozu state save --file $outside' succeeded: the main process can write under /etc"
  fi
  [[ "$refusal" == *"Read-only file system"* ]] || fail "'state save' under /etc/sozu failed for another reason than a read-only file system: ${refusal##*$'\n'}"
  [ ! -e "$outside" ] || fail "$outside exists after a refused save"
  say "   files and command socket: owned by sozu, a save under /etc/sozu refused as read-only"

  cp "$CONFIG" "$workdir/config.toml"
  printf '\n[clusters.reload-%s]\nprotocol = "http"\nfrontends = []\nbackends = []\n' "$pass" >>"$CONFIG"
  systemctl reload "$UNIT" || fail "systemctl reload failed"
  clusters="$(sozu_cli cluster list)" || fail "'sozu cluster list' failed"
  [[ "$clusters" == *"reload-$pass"* ]] || fail "systemctl reload did not apply the cluster added to $CONFIG"
  printf '[clusters\n' >>"$CONFIG"
  ! systemctl reload "$UNIT" || fail "systemctl reload succeeded with a configuration file that does not load"
  [ "$(systemctl is-active "$UNIT")" = active ] || fail "the unit is not active after a refused reload"
  cat "$workdir/config.toml" >"$CONFIG"
  check_traffic "after reload"

  before="$(unit_pids | sort | tr '\n' ' ')"
  sozu_cli upgrade --worker 0 >/dev/null || fail "'sozu upgrade --worker 0' failed"
  check_processes "after the worker upgrade"
  after="$(unit_pids | sort | tr '\n' ' ')"
  [ "$before" != "$after" ] || fail "the worker upgrade started no new process (pids: $before)"
  check_traffic "after the worker upgrade"
  say "   worker upgrade: new worker, same credentials"

  before="$(main_pid)"
  sozu_cli upgrade >/dev/null || fail "'sozu upgrade' of the main process failed"
  main_changed() { [ "$(main_pid)" != "$before" ] && [ "$(main_pid)" = "$(cat /run/sozu/sozu.pid 2>/dev/null)" ]; }
  wait_until "systemd to follow the new main process" 20 main_changed
  # The old main hands the main PID over to the new one before it commits, so
  # systemd takes the new main's READY=1 and ends the reload window the old
  # main opened. A unit still `reloading` here waits for systemd's reload
  # timeout (90 s) and ends with `ReloadResult=timeout`.
  unit_is_active() { [ "$(systemctl is-active "$UNIT" || true)" = active ]; }
  wait_until "the unit to be active again after the main upgrade" 10 unit_is_active
  state=active
  check_processes "after the main upgrade"
  check_traffic "after the main upgrade"
  say "   main upgrade: pid $before replaced by $(main_pid), same credentials, unit $state"

  sozu_cli listener http add -a "127.0.0.1:$RUNTIME_PORT" >/dev/null || fail "adding a listener on port $RUNTIME_PORT failed"
  sozu_cli listener http activate --address "127.0.0.1:$RUNTIME_PORT" >/dev/null || fail "activating the listener on port $RUNTIME_PORT failed"
  sozu_cli frontend http add --address "127.0.0.1:$RUNTIME_PORT" --hostname "$HOSTNAME_UNDER_TEST" id app >/dev/null || fail "adding a frontend on port $RUNTIME_PORT failed"
  wait_until "HTTP 200 on port $RUNTIME_PORT, bound at run time" 10 http_answers "$RUNTIME_PORT"
  say "   listener added at run time: port $RUNTIME_PORT answers"

  restarts="$(systemctl show --property NRestarts --value "$UNIT")"
  [ "$restarts" = 0 ] || fail "systemd restarted the unit $restarts time(s)"
  suspicious="$(journalctl -u "$UNIT" --no-pager --since "$started" | grep -E 'SIGSYS|status=31|dumped core|panicked|code=killed' || true)"
  [ -z "$suspicious" ] || fail "the journal shows a killed or panicked process: $suspicious"

  systemctl restart "$UNIT" || fail "systemctl restart failed"
  check_processes "after restart"
  check_traffic "after restart"
  systemctl stop "$UNIT" || fail "systemctl stop failed"
  [ "$(systemctl show --property Result --value "$UNIT")" = success ] || fail "the unit did not stop cleanly"
  [ ! -e /run/sozu ] || fail "/run/sozu is still there after stop"
  say "   restart and stop: clean"
}

# One instance of the template, under the drop-in as shipped. Its PID file is
# the unit's `PIDFile=`, in the instance's runtime directory, the one
# directory of /run it may write.
instance_scenario() {
  local before state pid_file
  pass=template
  say "== pass '$pass' ($INSTANCE_UNIT)"

  install -m 0644 "$here/sozu@.service" /etc/systemd/system/sozu@.service
  mkdir -p "$TEMPLATE_DROP_IN_DIR"
  install -m 0644 "$here/hardening.conf" "$TEMPLATE_DROP_IN_DIR/hardening.conf"
  systemctl daemon-reload
  pid_file="$(systemctl show --property PIDFile --value "$INSTANCE_UNIT")"
  [ "$pid_file" = "/run/sozu-$INSTANCE/sozu.pid" ] ||
    fail "the PIDFile= of $INSTANCE_UNIT is '$pid_file', not in /run/sozu-$INSTANCE where the instance writes it"

  systemctl start "$INSTANCE_UNIT" || fail "systemctl start $INSTANCE_UNIT failed"
  [ "$(systemctl is-active "$INSTANCE_UNIT")" = active ] || fail "$INSTANCE_UNIT is not active after start"
  wait_until "HTTP 200 on port $INSTANCE_PORT" 10 http_answers "$INSTANCE_PORT"
  expect_owner_and_mode "/run/sozu-$INSTANCE" "sozu:sozu 750"
  expect_owner_and_mode "$pid_file" "sozu:sozu 600"
  say "   started: port $INSTANCE_PORT answers, PID file $pid_file"

  before="$(main_pid "$INSTANCE_UNIT")"
  /usr/bin/sozu --config "$INSTANCE_CONFIG" upgrade >/dev/null || fail "'sozu upgrade' of the instance's main process failed"
  instance_main_changed() {
    local now
    now="$(main_pid "$INSTANCE_UNIT")"
    [ "$now" != 0 ] && [ "$now" != "$before" ] && [ "$now" = "$(cat "$pid_file" 2>/dev/null)" ]
  }
  wait_until "systemd to follow the instance's new main process" 20 instance_main_changed
  # As for sozu.service above, the old main hands the main PID over before it
  # commits, so the instance is `active` again, not left `reloading` until
  # systemd's reload timeout.
  instance_is_active() { [ "$(systemctl is-active "$INSTANCE_UNIT" || true)" = active ]; }
  wait_until "$INSTANCE_UNIT to be active again after the main upgrade" 10 instance_is_active
  state=active
  wait_until "HTTP 200 on port $INSTANCE_PORT after the main upgrade" 10 http_answers "$INSTANCE_PORT"
  [ "$(systemctl show --property NRestarts --value "$INSTANCE_UNIT")" = 0 ] || fail "systemd restarted $INSTANCE_UNIT"
  say "   main upgrade: pid $before replaced by $(main_pid "$INSTANCE_UNIT"), unit $state"

  systemctl stop "$INSTANCE_UNIT" || fail "systemctl stop $INSTANCE_UNIT failed"
  [ "$(systemctl show --property Result --value "$INSTANCE_UNIT")" = success ] || fail "$INSTANCE_UNIT did not stop cleanly"
  [ ! -e "/run/sozu-$INSTANCE" ] || fail "/run/sozu-$INSTANCE is still there after stop"
  say "   stop: clean"
}

# ---------------------------------------------------------------- pre-flight

[ "$#" -eq 1 ] || { say "usage: $0 PATH_TO_SOZU_BINARY" >&2; exit 2; }
binary="$1"
[ -x "$binary" ] || fail "$binary is not an executable file"
[ "$(id -u)" -eq 0 ] || fail "run this script as root"
[ -d /run/systemd/system ] || fail "systemd is not the init system of this machine"
for tool in systemctl systemd-analyze systemd-sysusers systemd-run journalctl curl python3; do
  command -v "$tool" >/dev/null || fail "$tool is missing"
done
for path in "/etc/systemd/system/$UNIT" "/usr/lib/systemd/system/$UNIT" "/lib/systemd/system/$UNIT" \
  /etc/systemd/system/sozu@.service /usr/lib/systemd/system/sozu@.service /lib/systemd/system/sozu@.service \
  "$DROP_IN_DIR" "$TEMPLATE_DROP_IN_DIR" /etc/sozu /usr/bin/sozu /var/lib/sozu /var/log/sozu /run/sozu \
  "/run/sozu-$INSTANCE" /usr/lib/sysusers.d/sozu.conf; do
  [ ! -e "$path" ] || fail "$path exists: Sōzu is installed here, and this script would remove it"
done
# With this sysctl at or below a port, binding it proves nothing about the
# capability. Docker sets it to 0 inside a container.
unprivileged_from="$(cat /proc/sys/net/ipv4/ip_unprivileged_port_start)"
[ "$unprivileged_from" -gt "$HTTPS_PORT" ] || fail "net.ipv4.ip_unprivileged_port_start is $unprivileged_from: ports $HTTP_PORT, $RUNTIME_PORT, $INSTANCE_PORT and $HTTPS_PORT are not privileged here"
for port in "$HTTP_PORT" "$HTTPS_PORT" "$RUNTIME_PORT" "$INSTANCE_PORT" "$BACKEND_PORT"; do
  ! port_is_open "$port" || fail "port $port is already in use on 127.0.0.1"
done

# ------------------------------------------------------------------ install

installed=yes
say "== install ($(systemctl --version | head -n 1), kernel $(uname -r))"
getent passwd sozu >/dev/null || created_user=yes
install -D -m 0644 "$here/sozu.sysusers" /usr/lib/sysusers.d/sozu.conf
systemd-sysusers sozu.conf
[ "$(getent passwd sozu | cut -d: -f6,7)" = "/var/lib/sozu:/usr/sbin/nologin" ] || fail "unexpected sozu account: $(getent passwd sozu)"

install -m 0755 "$binary" /usr/bin/sozu
install -m 0644 "$here/sozu.service" "/etc/systemd/system/$UNIT"

# What Sōzu reads belongs to root: the service may read it, never change it.
install -d -m 0750 -o root -g sozu /etc/sozu /etc/sozu/pki
install -m 0640 -o root -g sozu "$repo/crates/lib/assets/certificate.pem" "$repo/crates/lib/assets/certificate_chain.pem" "$repo/crates/lib/assets/key.pem" /etc/sozu/pki/
# `worker_automatic_restart = false`: a worker the kernel kills must stay dead
# and fail the process count, not be replaced behind the test's back.
cat >"$CONFIG" <<EOF
saved_state = "/var/lib/sozu/state.json"
log_level = "info"
log_target = "stdout"
access_logs_target = "file:///var/log/sozu/access.log"
command_socket = "/run/sozu/sozu.sock"
command_buffer_size = 163_840
max_command_buffer_size = 1_638_400
pid_file_path = "/run/sozu/sozu.pid"
worker_count = 2
worker_automatic_restart = false
handle_process_affinity = false
max_connections = 500
buffer_size = 16_393
activate_listeners = true

[[listeners]]
protocol = "http"
address = "127.0.0.1:$HTTP_PORT"

[[listeners]]
protocol = "https"
address = "127.0.0.1:$HTTPS_PORT"
tls_versions = ["TLS_V12", "TLS_V13"]

[clusters.app]
protocol = "http"
load_balancing = "ROUND_ROBIN"
frontends = [
    { address = "127.0.0.1:$HTTP_PORT", hostname = "$HOSTNAME_UNDER_TEST" },
    { address = "127.0.0.1:$HTTPS_PORT", hostname = "$HOSTNAME_UNDER_TEST", certificate = "/etc/sozu/pki/certificate.pem", key = "/etc/sozu/pki/key.pem", certificate_chain = "/etc/sozu/pki/certificate_chain.pem" },
]
backends = [
    { address = "127.0.0.1:$BACKEND_PORT", backend_id = "backend-0" },
]
EOF
chown root:sozu "$CONFIG"
chmod 0640 "$CONFIG"

# The instance `alt` of sozu@.service: what it writes under /run lives in
# /run/sozu-alt, the runtime directory of that instance.
cat >"$INSTANCE_CONFIG" <<EOF
saved_state = "/var/lib/sozu/$INSTANCE.json"
log_level = "info"
log_target = "stdout"
command_socket = "/run/sozu-$INSTANCE/sozu.sock"
command_buffer_size = 163_840
max_command_buffer_size = 1_638_400
pid_file_path = "/run/sozu-$INSTANCE/sozu.pid"
worker_count = 2
worker_automatic_restart = false
handle_process_affinity = false
max_connections = 500
buffer_size = 16_393
activate_listeners = true

[[listeners]]
protocol = "http"
address = "127.0.0.1:$INSTANCE_PORT"

[clusters.app]
protocol = "http"
load_balancing = "ROUND_ROBIN"
frontends = [
    { address = "127.0.0.1:$INSTANCE_PORT", hostname = "$HOSTNAME_UNDER_TEST" },
]
backends = [
    { address = "127.0.0.1:$BACKEND_PORT", backend_id = "backend-0" },
]
EOF
chown root:sozu "$INSTANCE_CONFIG"
chmod 0640 "$INSTANCE_CONFIG"

workdir="$(mktemp -d)"
mkdir "$workdir/www"
say "hello from the backend" >"$workdir/www/index.html"
systemd-run --quiet --unit "$BACKEND_UNIT" python3 -m http.server "$BACKEND_PORT" --bind 127.0.0.1 --directory "$workdir/www"
wait_until "the backend on port $BACKEND_PORT" 10 port_is_open "$BACKEND_PORT"

# ----------------------------------------------------------------- scenario

scenario errno
scenario kill
instance_scenario

pass=""
say "PASS: $UNIT runs unprivileged under hardening.conf, in both system call filter modes, and $INSTANCE_UNIT survives a main upgrade"
