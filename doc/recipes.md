# Recipes: solutions for common problems, tips and tricks

- [Recipes: solutions for common problems, tips and tricks](#recipes-solutions-for-common-problems-tips-and-tricks)
- [Using port 80 or 443 as non root user](#using-port-80-or-443-as-non-root-user)
  - [Capabilities](#capabilities)
  - [iptables](#iptables)
- [Running Sōzu as an unprivileged user under systemd](#running-sōzu-as-an-unprivileged-user-under-systemd)
- [Running several instances with `sozu@.service`](#running-several-instances-with-sozuservice)
- [High availability architecture](#high-availability-architecture)

# Using port 80 or 443 as non root user

Port numbers under 1024 are usually not accessible to non root users. With sōzu,
we often need to listen on ports 80 (HTTP) and 443 (HTTPS). To avoid running
sōzu as root, here are some solutions to access those ports.

## Capabilities

Recent linux versions (> 2.2) come with a feature called capabilities, that can be
activated depending on the context. To create a listen socket on reserved ports,
we need the `CAP_NET_BIND_SERVICE` capability.

Under systemd, the unit grants it with `AmbientCapabilities=CAP_NET_BIND_SERVICE`
to an unprivileged `sozu` user. The drop-in `os-build/systemd/hardening.conf` does
that for the packaged unit, and confines Sōzu further: see
[Running Sōzu as an unprivileged user under systemd](#running-sōzu-as-an-unprivileged-user-under-systemd).

It is also possible to give the capability directly to the sozu binary with
`setcap 'cap_net_bind_service=+eip' /usr/bin/sozu`,
but then reserved ports would be accessible by any user than can execute sōzu (so they
could setup of TCP proxy for SSH, SMTP etc to their own software).
The unit file is the recommended way.

## Using unprivileged ports

Different firewalls can be used to route connections from reserved ports to other unprivileged ports.
Most common redirections follow 80 -> 8080 and 443 -> 8443.

### iptables

iptables can be utilized, using a simple nat.

```
iptables -t nat -A PREROUTING -p tcp --dport 80 -j REDIRECT --to-ports 8080
iptables -t nat -A PREROUTING -p tcp --dport 443 -j REDIRECT --to-ports 8443
```

### firewalld

firewalld's syntax is very similiar to iptables. It can be made permanent using `--permanent`.

```
firewall-cmd --direct --add-rule ipv4 nat PREROUTING 0 -p tcp --dport 80 -j REDIRECT --to-port 8080
firewall-cmd --direct --add-rule ipv4 nat PREROUTING 0 -p tcp --dport 443 -j REDIRECT --to-port 8443
```

Note that any software running under the same uid as sōzu will be able to listen on
the 8080 and 8443 ports, because those ports are unprivileged and sōzu sets up
listen socket with the `SO_REUSEPORT` option.

# Running Sōzu as an unprivileged user under systemd

The units in `os-build/systemd/` run Sōzu as root. Sōzu does not need root: it needs
to bind its ports, to read its configuration and its keys, and to write in three
directories. `os-build/systemd/hardening.conf` is an opt-in drop-in for those units
that gives it exactly that:

- the main process and its workers run as the `sozu` user, with
  `CAP_NET_BIND_SERVICE` as their only capability and no way to gain another
  (`NoNewPrivileges=`, a bounding set of one capability);
- the file system is read-only for them, except `/run/sozu`, `/var/lib/sozu`,
  `/var/log/sozu` and a private `/tmp`; `/home` and `/root` are out of reach;
- a system call filter (`@system-service`) refuses, among others, `mount(2)`,
  `bpf(2)`, `ptrace(2)` and kernel module loading.

On systemd 255, `systemd-analyze security sozu.service` rates the packaged unit 9.6
("UNSAFE") and the same unit with the drop-in 1.8 ("OK").

The drop-in limits what a process of Sōzu can do to the host once it is taken over.
It does not separate the workers from the main process: they share the `sozu`
account, so a worker can still read the private keys and reach the command socket.
The container image is not concerned either, it still runs Sōzu as root.

## Installing the drop-in

As root, from a checkout of this repository:

```
# 1. The account.
install -D -m 0644 os-build/systemd/sozu.sysusers /usr/lib/sysusers.d/sozu.conf
systemd-sysusers sozu.conf

# 2. What Sōzu reads stays owned by root: `sozu` may read it, never change it.
#    The last line takes the configuration and each private key it names.
chgrp -R sozu /etc/sozu
chmod 0750 /etc/sozu
chmod 0640 /etc/sozu/config.toml /etc/sozu/pki/key.pem

# 3. The drop-in, then a restart: a reload or `sozu upgrade` keeps the identity
#    of the running processes.
install -D -m 0644 os-build/systemd/hardening.conf /etc/systemd/system/sozu.service.d/hardening.conf
systemctl daemon-reload
systemctl restart sozu
```

Before the restart, check the configuration against what the unit can reach:

- every file it names (certificates, keys, custom answers, saved state) must be
  readable by `sozu`, and none may live under `/home`, `/root` or `/tmp`;
- `command_socket` and `pid_file_path` belong under `/run/sozu/`, and
  `saved_state` under `/var/lib/sozu/`, as in `os-build/config.toml`. systemd
  creates both directories, and hands an existing `/var/lib/sozu` and its
  content over to `sozu` at the first start, so a saved state written by a
  root-run Sōzu needs no `chown`;
- a `file://` log target belongs under `/var/log/sozu/`, which systemd creates
  too. `stdout`, the packaged default, goes to the journal and needs nothing.

Then check the result:

```
systemctl show -p User -p NoNewPrivileges -p ProtectSystem sozu.service
ps -o user,pid,args -u sozu
systemd-analyze security sozu.service
```

## What changes in daily use

- **The command line needs root or `sozu`.** The command socket belongs to `sozu`
  with mode `0600`: `sudo sozu --config /etc/sozu/config.toml status`.
- **`sozu state save --file` belongs under `/var/lib/sozu`.** The main process
  writes the file, not the command line. A path under `/etc` is refused as a
  read-only file system, and one under `/home` or `/root` for lack of permission.
  A path under `/tmp` succeeds, in the unit's private `/tmp`: the file is not
  where the operator looks for it.
- **A `file://` log target is the service's to create.** The `sozu` commands
  root runs (`status`, `state save`, `upgrade`, …) never open the log targets of
  the configuration they are given: they write their own lines to their standard
  output, and `sozu config check` reads the targets without opening them. The
  unit creates a missing file at its start, owned by `sozu` and readable by its
  owner only under this drop-in's `UMask=0077`. A file owned by root in
  `/var/log/sozu`, left by a release up to 2.3.8 whose commands did create it,
  or by log rotation, stops Sōzu from starting (`could not open log file`,
  `Permission denied`): give it to `sozu` (`chown sozu:sozu`), and have log
  rotation recreate it with that owner. `sozu connector acme`,
  `sozu connector pki`, `sozu connector pulsar`, `sozu exporter prometheus` and
  `sozu exporter pulsar` are services and do open the targets: run them as `sozu`
  too.
- **A listener `interface` on a kernel before 5.7** needs `CAP_NET_RAW`: add it to
  `AmbientCapabilities=` and `CapabilityBoundingSet=` in the drop-in (see
  [configure.md](./configure.md)).
- **`sozu@.service`.** The same file works as
  `/etc/systemd/system/sozu@.service.d/hardening.conf`. An instance may write
  under `/run` in its own runtime directory only, `/run/sozu-<instance>/`, where
  the unit's `PIDFile=` points: set
  `pid_file_path = "/run/sozu-<instance>/sozu.pid"` in
  `/etc/sozu/<instance>.toml`, and put `command_socket` there too. This holds
  without the drop-in as well: see
  [Running several instances with `sozu@.service`](#running-several-instances-with-sozuservice).

If a legitimate use is refused, relax one directive in a second drop-in instead
of removing this one. The drop-in itself lists three directives that were left
out, and why.

## How it is tested

`os-build/systemd/test-hardening.sh` installs the packaged unit and the drop-in on
a throwaway machine, under a real systemd, and drives a start, traffic on ports
below 1024, a reload, a worker upgrade, a main process upgrade, a listener added
at run time, a restart and a stop. After the start, each upgrade and the restart
it reads the credentials of every process of the unit from `/proc`. It runs the
scenario a second time with the system call filter killing instead of returning
`EPERM`, so that a call outside the filter cannot go unnoticed. The
`systemd-hardening` CI job runs it on every change, on GitHub's `ubuntu-latest`
image (systemd 255 when this was written), with the default build (jemalloc and
aws-lc-rs). Other feature sets and older systemd versions are not covered.
A third pass starts an instance of `sozu@.service` under the same drop-in and
upgrades its main process.

# Running several instances with `sozu@.service`

The packaged template unit `sozu@.service` runs one Sōzu per configuration
file: `systemctl start sozu@edge` reads `/etc/sozu/edge.toml`. systemd creates
`/run/sozu-edge/` for that instance, removes it when the instance stops, and
expects the main process's PID file in it, at `/run/sozu-edge/sozu.pid`. Name
it in the instance's configuration, beside the instance's own command socket
and saved state:

```toml
command_socket = "/run/sozu-edge/sozu.sock"
pid_file_path = "/run/sozu-edge/sozu.pid"
saved_state = "/var/lib/sozu/edge.json"
```

The PID file is not optional under this unit. On `sozu upgrade` the main
process that systemd started exits once its replacement runs, and systemd
reads the PID file to learn the new main process: when the file is missing or
elsewhere, systemd takes the instance for stopped and stops what is left of
it, the new main process and its workers included.

The `sozu` commands reach an instance through its configuration file:
`sozu --config /etc/sozu/edge.toml status`.

# Running Sōzu from the RPM with SELinux

On a system whose SELinux policy is `targeted`, the RPM brings `sozu-selinux`. It
confines the service, instances of `sozu@.service` included, to the domain `sozu_t`. The
`sozu` commands that you type stay in your own domain.

By default, the service:

- connects to a backend on any TCP port;
- listens on the ports of HTTP: those that `semanage port -l` lists for `http_port_t` (80,
  443, 8008, 8009, 8443 and others), and for TCP those of `http_cache_port_t` (8080 and
  others). It is refused any other one outside of `net.ipv4.ip_local_port_range`;
- reads the certificates and keys of `/etc/sozu`, `/etc/pki` and `/etc/letsencrypt`;
- writes under `/var/lib/sozu`, `/run/sozu`, `/run/sozu-<instance>` and `/var/log/sozu`,
  and its log files in `/var/log` itself;
- does not read the processes of the users: the audit trail says `actor_comm=unknown`,
  and still has the user, the UID, the GID and the PID of the client.

It also runs without the capability that lets root ignore the mode of a file. A key that
belongs to another account and is closed to the others, such as `-rw------- acme`, is
refused, although Sōzu runs as root: give the file to root.

## Before upgrading from an RPM up to 2.3.8

The policy of those RPMs confined nothing. **If a listener uses a port outside of the
list above, declare this port before you install the new package**, for each protocol
that it uses.

Look first at the type that the port has now, among the single ports and the ranges of
`semanage port -l`. The command below does not refuse a port of another service: it takes
the port from it, and succeeds. A port whose only type is `reserved_port_t`,
`hi_reserved_port_t`, `unreserved_port_t` or `ephemeral_port_t` belongs to no service. With
any other type, such as `ssh_port_t` for 22 or `vnc_port_t` for 5900 to 5983:

- if a program of this machine listens on this port, or connects to it on another one,
  leave the type alone, and let Sōzu listen on any port: `setsebool -P sozu_bind_any on`;
- otherwise, the command does no harm.

```sh
sudo semanage port -a -t http_port_t -p tcp 7777 # `-p udp` for a UDP listener
```

`semanage port -d -p tcp 7777` gives the port back.

On EL 9, `http_port_t` has no UDP port at all: a UDP listener needs this command for 443
as well.

For a port of `net.ipv4.ip_local_port_range`, 32768 to 60999 by default, the kernel does
not ask SELinux, for TCP or for UDP. Sōzu, like any other service, can listen there
without this command, and no rule or boolean of the policy prevents it.

The installation of `sozu-selinux` ends with a warning that names each port that SELinux
would refuse, and that it finds in the configuration files of `/etc/sozu` or in the states saved in
`/var/lib/sozu`. It gives a command for the ports of no service only. As root,
`/usr/libexec/sozu/check-ports` prints it again, and reads the files that you name if
yours are elsewhere. It does not know a listener that was added with
`sozu listener` and not saved.

Without the command, nothing breaks at the installation, nor at the `sozu upgrade` that
follows: the listening sockets go from one process to the next. But a process that starts
later cannot open the port any more, and logs `failed to activate listener with address
0.0.0.0:7777: … Permission denied`:

- Sōzu, at its next restart, serves the other listeners;
- a worker that crashes is missing: Sōzu goes on with the others, and launches one again
  after a second, then less and less often, up to every 30 seconds, until SELinux allows
  the port. `sozu status` says that a worker is missing, and why;
- a worker of 2.3.8 that crashes before `sozu upgrade` is started again without end.

So if the warning shows, do what it says first, then `sozu upgrade`.

A policy change of your own that allowed `init_t` something for Sōzu has no more effect.
Look for its counterpart below.

## Ports and paths outside of the defaults

| Need | Command |
|---|---|
| listen on another port | `semanage port -a -t http_port_t -p tcp 7777` (see above: it takes the port from the service that has it) |
| listen on any port, TCP and UDP | `setsebool -P sozu_bind_any on` |
| reach backends on the ports of HTTP only | `setsebool -P sozu_connect_any off` |
| name the command behind a client in the audit trail | `setsebool -P sozu_read_user_processes on`, for a client in the session of a user: Sōzu can then also read the environment of the shells of root |
| certificates in another directory | `semanage fcontext -a -t cert_t '/srv/certs(/.*)?'`, then `restorecon -R /srv/certs` |
| saved state in another directory | the same with `sozu_var_lib_t` |
| log files in another directory | the same with `sozu_log_t` |
| command socket and PID file in another directory | the same with `sozu_var_run_t` |

A `unix://` target of the logs works for the socket of syslog. Another one belongs to
a service that has a type of its own, and needs a module of yours.

`semanage` is in the package `policycoreutils-python-utils`, which `sozu-selinux`
installs.

## When something is refused

`ausearch -m avc -ts recent` lists what SELinux refused. To know whether SELinux is the
cause, let Sōzu alone through, without turning SELinux off, and put it back after the
test:

```sh
sudo semanage permissive -a sozu_t
sudo semanage permissive -d sozu_t
```

If a legitimate use of Sōzu is refused with none of the settings above for it, open an
issue with the lines of `ausearch`.

# High availability architecture

TODO

