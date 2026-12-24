//! Where the client looks for a `command_socket` given as a relative path.
//!
//! These tests change the working directory of the process, which is why they
//! have a file of their own and are one test.

use std::{env, fs, path::PathBuf};

use sozu_client::{channel::ConnectionProperties, config::canonicalize_command_socket};

#[test]
fn a_relative_command_socket_starts_at_the_directory_of_the_configuration() {
    let root = tempfile::tempdir().expect("a temporary directory");
    let root = root.path().canonicalize().expect("its canonical path");
    let (etc, run) = (root.join("etc"), root.join("run"));
    fs::create_dir(&etc).expect("to create the directory of the configuration");
    fs::create_dir(&run).expect("to create the directory of the socket");
    let absolute = root.join("absolute.sock").display().to_string();

    // The client may be started from anywhere, the directory of the
    // configuration included, which it is then given without a directory.
    for (working_directory, configuration) in [
        (&root, etc.join("sozu.toml")),
        (&root, PathBuf::from("etc/sozu.toml")),
        (&etc, PathBuf::from("sozu.toml")),
    ] {
        env::set_current_dir(working_directory).expect("to change the working directory");

        for (command_socket, expected) in [
            ("./sozu.sock", etc.join("sozu.sock")),
            ("sozu.sock", etc.join("sozu.sock")),
            ("../run/sozu.sock", run.join("sozu.sock")),
            (absolute.as_str(), root.join("absolute.sock")),
        ] {
            fs::write(
                &configuration,
                format!("command_socket = \"{command_socket}\"\nmax_connections = 10\n"),
            )
            .expect("to write the configuration of Sōzu");
            let context = format!("{command_socket} in {configuration:?}");

            let config = sozu_client::config::try_from(&configuration).expect("a configuration");
            assert_eq!(
                canonicalize_command_socket(&configuration, &config).expect("a path"),
                expected,
                "{context}"
            );
            assert_eq!(
                ConnectionProperties::try_from(&configuration)
                    .expect("connection properties")
                    .socket,
                expected,
                "{context}, through the connection properties"
            );
            assert_eq!(
                PathBuf::from(config.command_socket_path().expect("the path of Sōzu")),
                expected,
                "{context}, for Sōzu itself"
            );
        }
    }
}
