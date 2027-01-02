//! `os-build/selinux/check-ports.sh` ends the installation of the RPM with the command
//! that allows each port which SELinux refuses to Sōzu. `semanage port -a` takes a port
//! from the service that has it, and succeeds: the script must give this command for a
//! port of no service only. The saved state that it reads belongs to Sōzu, so a
//! compromised Sōzu can write any number there.
//!
//! The commands of SELinux are replaced: the machine of a developer has none.

use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

/// What `semanage port -l -n` prints on AlmaLinux 10.3, for the ports of this test.
const TYPES: &str = "\
dns_port_t                     tcp      53, 853
dns_port_t                     udp      53, 853
ephemeral_port_t               tcp      32768-60999
ephemeral_port_t               udp      32768-60999
hi_reserved_port_t             tcp      512-1023
http_cache_port_t              tcp      8080, 8118, 8123, 10001-10010
http_cache_port_t              udp      3130
http_port_t                    tcp      80, 81, 443, 488, 8008, 8009, 8443, 9000
http_port_t                    udp      80, 443
reserved_port_t                tcp      1-511
reserved_port_t                udp      1-511
ssh_port_t                     tcp      22
unreserved_port_t              tcp      61000-65535, 1024-32767
unreserved_port_t              udp      61000-65535, 1024-32767
vnc_port_t                     tcp      5900-5983
websm_port_t                   tcp      9090
";

struct Machine(tempfile::TempDir);

impl Machine {
    /// A machine on which `semanage port -l` prints `types`, or fails if it is empty.
    fn new(types: &str) -> Self {
        let machine = Self(tempfile::tempdir().expect("a directory"));
        fs::write(machine.path().join("types"), types).expect("write the types");
        let semanage = "[ -s \"${0%/*}/types\" ] && cat \"${0%/*}/types\"";
        machine.command("semanage", semanage);
        machine.command("getsebool", "echo \"$1 --> off\"");
        machine.command("sysctl", "printf '32768\\t60999\\n'");
        machine
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn command(&self, name: &str, body: &str) {
        let file = self.path().join(name);
        fs::write(&file, format!("#!/bin/sh\n{body}\n")).expect("write a command");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).expect("make it run");
    }

    /// What the script prints for the file `name` that contains `content`: the commands
    /// to paste, the ports of another service, and the errors.
    fn check(&self, name: &str, content: &str) -> (Vec<String>, Vec<String>, String) {
        let file = self.path().join(name);
        fs::write(&file, content).expect("write the file to read");
        let script = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../os-build/selinux/check-ports.sh"
        );
        let path = std::env::var("PATH").expect("PATH");
        let output = Command::new("bash")
            .arg(script)
            .arg(&file)
            .env("PATH", format!("{}:{path}", self.path().display()))
            .output()
            .expect("run the script");
        assert!(
            output.status.success(),
            "an installation goes on: {output:?}"
        );
        let said = String::from_utf8(output.stdout).expect("UTF-8");
        let lines = |found: &str| {
            let lines = said.lines().map(str::trim);
            lines
                .filter(|line| line.contains(found))
                .map(ToOwned::to_owned)
                .collect()
        };
        let errors = String::from_utf8(output.stderr).expect("UTF-8");
        (lines("semanage"), lines(" has the type "), errors)
    }
}

/// A listener in a saved state, with its port as it is written.
fn saved(kind: &str, ip: &str, port: &str) -> String {
    format!(
        r#"{{"id":"0","content":{{"ADD_{kind}_LISTENER":{{"address":{{"ip":{{"inner":{ip}}},"port":{port}}},"expect_proxy":false}}}}}}"#
    )
}

/// No command to paste takes a port from another service, however the port is written.
///
/// TO SEE THIS RED: in the last `awk` of `check-ports.sh`, use `$2` in place of
/// `$2 + 0`, or keep only the types of single ports.
#[test]
fn the_port_of_another_service_gets_no_command() {
    const V4: &str = r#"{"V4":0}"#;
    const V6: &str = r#"{"V6":{"low":0,"high":0}}"#;
    let machine = Machine::new(TYPES);
    let state = |kind, ip, port| ("state.json", saved(kind, ip, port));
    let toml = |address: &str, protocol: &str| {
        let text = format!("[[listeners]]\nprotocol = \"{protocol}\"\naddress = \"{address}\"\n");
        ("config.toml", text)
    };
    for ((name, content), expected) in [
        (
            state("HTTP", V4, "9090"),
            "tcp port 9090 has the type websm_port_t",
        ),
        (
            state("HTTPS", V6, "9090"),
            "tcp port 9090 has the type websm_port_t",
        ),
        (
            state("TCP", V4, "22"),
            "tcp port 22 has the type ssh_port_t",
        ),
        (
            state("TCP", V4, "022"),
            "tcp port 22 has the type ssh_port_t",
        ),
        (
            state("TCP", V6, "00022"),
            "tcp port 22 has the type ssh_port_t",
        ),
        (
            state("HTTP", V4, "5905"),
            "tcp port 5905 has the type vnc_port_t",
        ),
        (
            state("HTTP", V4, "05983"),
            "tcp port 5983 has the type vnc_port_t",
        ),
        (
            state("UDP", V6, "53"),
            "udp port 53 has the type dns_port_t",
        ),
        (
            toml("0.0.0.0:22", "tcp"),
            "tcp port 22 has the type ssh_port_t",
        ),
        (
            toml("[::]:022", "https"),
            "tcp port 22 has the type ssh_port_t",
        ),
        (
            toml("[::1]:5900", "http"),
            "tcp port 5900 has the type vnc_port_t",
        ),
        (
            toml("[::]:0853", "udp"),
            "udp port 853 has the type dns_port_t",
        ),
        (
            toml("0.0.0.0:3130", "udp"),
            "udp port 3130 has the type http_cache_port_t",
        ),
    ] {
        let (commands, owned, _) = machine.check(name, &content);
        assert_eq!(commands, [""; 0], "{content}");
        assert_eq!(owned.len(), 1, "{content}: {owned:?}");
        assert!(owned[0].starts_with(expected), "{content}: {owned:?}");
    }
}

/// A port of no service gets the command for its protocol. One that SELinux allows, or
/// does not check, gets nothing.
///
/// TO SEE THIS RED: in the last `awk` of `check-ports.sh`, delete the line that leaves out
/// what the policy calls a port without a service, or the one that reads `unchecked`.
#[test]
fn the_port_of_no_service_gets_its_command() {
    let machine = Machine::new(TYPES);
    for (protocol, port, expected) in [
        (
            "http",
            "7777",
            Some("semanage port -a -t http_port_t -p tcp 7777"),
        ),
        (
            "udp",
            "7774",
            Some("semanage port -a -t http_port_t -p udp 7774"),
        ),
        (
            "tcp",
            "600",
            Some("semanage port -a -t http_port_t -p tcp 600"),
        ),
        (
            "udp",
            "300",
            Some("semanage port -a -t http_port_t -p udp 300"),
        ),
        // It has a type for TCP only.
        (
            "udp",
            "9090",
            Some("semanage port -a -t http_port_t -p udp 9090"),
        ),
        (
            "tcp",
            "61000",
            Some("semanage port -a -t http_port_t -p tcp 61000"),
        ),
        ("https", "443", None),
        ("http", "10005", None),
        ("udp", "443", None),
        ("tcp", "40000", None),
        ("udp", "40000", None),
    ] {
        let listener =
            format!("[[listeners]]\naddress = \"[::]:{port}\"\nprotocol = \"{protocol}\"\n");
        let (commands, owned, errors) = machine.check("config.toml", &listener);
        assert_eq!(commands, Vec::from_iter(expected), "{listener}");
        assert_eq!((owned, &*errors), (Vec::new(), ""), "{listener}");
    }
}

/// A number that is not a port gets nothing. The range that SELinux does not check comes
/// from the kernel, and holds no port under 1024.
///
/// TO SEE THIS RED: in the last `awk` of `check-ports.sh`, delete the line that reads
/// `65535`, `ephemeral` in the pattern, or `port >= 1024 &&`.
#[test]
fn the_edges_of_the_ports() {
    let machine = Machine::new(TYPES);
    let check = |port| machine.check("state.json", &saved("TCP", r#"{"V4":0}"#, port));
    for port in ["0", "65536", "65558", "99999999999999999999999999999999"] {
        assert_eq!(check(port), (vec![], vec![], String::new()), "{port}");
    }
    for (range, port) in [
        ("", "40000"),
        ("50000\\t60999", "40000"),
        ("500\\t60999", "600"),
    ] {
        machine.command("sysctl", &format!("printf '{range}'"));
        let command = format!("semanage port -a -t http_port_t -p tcp {port}");
        assert_eq!(check(port).0, [command], "{range:?}");
    }
}

/// Without the types of the ports, the script says that it checked nothing.
#[test]
fn unknown_types_are_said() {
    let machine = Machine::new("");
    let (commands, owned, errors) = machine.check("state.json", &saved("TCP", r#"{"V4":0}"#, "22"));
    assert_eq!((commands, owned), (Vec::new(), Vec::new()));
    assert!(errors.contains("run it as root"), "{errors:?}");
}
