//! What the errors of a configuration file say: where to look, never the text of
//! the file, which can hold a credential.

use std::fs;

use config::ConfigError;
use sozu_client::config::{Error, try_from};

const SECRET: &str = "FAKE-S3CRET";

/// Load `content`, which is not a configuration: the message of the error and
/// the path of the file. `main` prints the `Debug` of an error that it returns,
/// so that one hides the text of the file too.
fn message_of(content: &str) -> (String, String) {
    let directory = tempfile::tempdir().expect("a directory");
    let path = directory.path().join("sozu.toml");
    fs::write(&path, content).expect("to write the file");

    let error = try_from(&path).expect_err("not a configuration");
    let (Error::Build(_, detail) | Error::Deserialize(detail)) = &error else {
        panic!("an error of the file, got {error:?}");
    };
    assert!(
        detail.to_string().contains(SECRET),
        "the test needs an error that holds the secret, got {detail}"
    );
    let debug = format!("{error:?}");
    assert!(!debug.contains(SECRET), "got {debug}");
    assert!(debug.contains(&path.display().to_string()), "got {debug}");

    (error.to_string(), path.display().to_string())
}

#[test]
fn a_syntax_error_says_where_and_not_what() {
    let (message, path) = message_of(&format!("worker_count = 1\nkey = \"{SECRET}\" oops\n"));

    assert!(!message.contains(SECRET), "got {message}");
    assert!(message.contains(&path), "got {message}");
    assert!(message.contains("at line 2, column "), "got {message}");
}

#[test]
fn a_wrong_type_names_the_key_and_not_the_value() {
    let (message, path) = message_of(&format!("worker_count = \"{SECRET}\"\n"));

    assert!(!message.contains(SECRET), "got {message}");
    assert!(message.contains(&path), "got {message}");
    assert!(message.contains("`worker_count`"), "got {message}");
    assert!(message.contains("expected an integer"), "got {message}");
}

/// The text of this one comes from serde, or from the crate `config` in its place.
#[test]
fn an_unknown_word_names_the_key_and_not_the_word() {
    let (message, path) = message_of(&format!(
        "[[listeners]]\naddress = \"127.0.0.1:8080\"\nprotocol = \"{SECRET}\"\n"
    ));

    assert!(!message.contains(SECRET), "got {message}");
    assert!(message.contains(&path), "got {message}");
    assert!(message.contains("for key `listeners[0]"), "got {message}");
}

#[test]
fn an_unknown_key_is_said_to_be_one() {
    let (message, path) = message_of(&format!(
        "[[listeners]]\naddress = \"127.0.0.1:8080\"\nprotocol = \"http\"\n{SECRET} = 1\n"
    ));

    assert!(!message.contains(SECRET), "got {message}");
    assert!(message.contains(&path), "got {message}");
    assert!(message.contains("unknown key"), "got {message}");
}

#[test]
fn a_missing_file_is_said_to_be_missing() {
    let directory = tempfile::tempdir().expect("a directory");
    let path = directory.path().join("nowhere.toml");

    let message = try_from(&path).expect_err("no file").to_string();

    assert!(message.contains(&path.display().to_string()), "{message}");
    assert!(message.contains("not found"), "{message}");
}

/// The errors that a file of Sōzu does not lead to today.
#[test]
fn no_free_text_is_shown_at_any_depth() {
    let texts = || {
        [
            ConfigError::Message(SECRET.to_owned()),
            ConfigError::Foreign(SECRET.into()),
            ConfigError::Foreign(Box::new(std::io::Error::other(SECRET))),
            ConfigError::PathParse {
                cause: SECRET.into(),
            },
            ConfigError::FileParse {
                uri: None,
                cause: format!("TOML parse error at line 1, column {SECRET}").into(),
            },
        ]
    };
    let nested = texts().map(|error| ConfigError::At {
        error: Box::new(ConfigError::At {
            error: Box::new(error),
            origin: None,
            key: Some("inner".to_owned()),
        }),
        origin: Some("sozu.toml".to_owned()),
        key: None,
    });

    for error in nested {
        let error = Error::Deserialize(error);
        let message = error.to_string();
        assert!(!format!("{error:?}{message}").contains(SECRET), "{message}");
        assert!(message.contains("`inner`"), "got {message}");
        assert!(message.contains("sozu.toml"), "got {message}");
    }
    for error in texts() {
        let error = Error::Build("sozu.toml".to_owned(), error);
        assert!(!format!("{error:?}{error}").contains(SECRET), "{error}");
    }
}
