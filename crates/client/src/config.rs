//! # Configuration module
//!
//! This module provides helpers to load Sōzu configuration

use std::{
    fmt,
    path::{Path, PathBuf},
};

use config::{ConfigError, File};
use sozu_command_lib::config::{Config, ConfigBuilder, ConfigError as ConfigBuilderError};

// -----------------------------------------------------------------------------
// Error

/// The `Display` and the `Debug` of `Build` and `Deserialize` say where the file
/// is wrong and do not quote it, see [`WithoutText`]. Their content is the whole
/// error, for a caller that matches the variant.
#[derive(thiserror::Error)]
pub enum Error {
    #[error("failed to load configuration from path '{path}', {}", WithoutText(.1), path = .0)]
    Build(String, ConfigError),
    #[error(
        "failed to deserialize configuration keys-values into internal structure, {}",
        WithoutText(.0)
    )]
    Deserialize(ConfigError),
    #[error("failed to convert configuration into internal representation structure, {0}")]
    Convert(ConfigBuilderError),
    #[error("failed to convert path to utf-8 string, there is incompatibility, {0}")]
    PathIsInvalid(String),
    #[error("failed to canonicalize the command socket path, {0}")]
    Canonicalize(std::io::Error),
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Build(path, error) => f
                .debug_tuple("Build")
                .field(path)
                .field(&WithoutText(error))
                .finish(),
            Self::Deserialize(error) => f
                .debug_tuple("Deserialize")
                .field(&WithoutText(error))
                .finish(),
            Self::Convert(error) => f.debug_tuple("Convert").field(error).finish(),
            Self::PathIsInvalid(path) => f.debug_tuple("PathIsInvalid").field(path).finish(),
            Self::Canonicalize(error) => f.debug_tuple("Canonicalize").field(error).finish(),
        }
    }
}

/// An error of the crate `config` without the text of the file: its category,
/// the name of the file, the key, the expected type and the place, when they are
/// known.
///
/// `ConfigError` quotes the line of a syntax error, the value that has a wrong
/// type and the word that an enum does not have, in its `Debug` too. The file can
/// hold a credential, and an error goes to a log, to Sentry, or to the standard
/// error, where `main` prints the `Debug` of the one it returns.
pub struct WithoutText<'a>(pub &'a ConfigError);

impl fmt::Debug for WithoutText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for WithoutText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (mut error, mut key, mut origin) = (self.0, None, None);
        while let ConfigError::At {
            error: inner,
            origin: at_origin,
            key: at_key,
        } = error
        {
            error = inner;
            key = key.or(at_key.as_ref());
            origin = origin.or(at_origin.as_ref());
        }

        match error {
            ConfigError::Frozen => f.write_str("the configuration is frozen")?,
            ConfigError::NotFound(missing) => {
                key = Some(missing);
                f.write_str("missing value")?;
            }
            ConfigError::PathParse { .. } => f.write_str("invalid name of a key")?,
            ConfigError::FileParse { cause, uri } => {
                origin = origin.or(uri.as_ref());
                f.write_str("invalid syntax or number")?;
                if let Some((line, column)) = position(&cause.to_string()) {
                    write!(f, " at line {line}, column {column}")?;
                }
            }
            ConfigError::Type {
                origin: type_origin,
                expected,
                key: type_key,
                ..
            } => {
                key = key.or(type_key.as_ref());
                origin = origin.or(type_origin.as_ref());
                write!(f, "invalid type, expected {expected}")?;
            }
            ConfigError::Foreign(cause) => match cause.downcast_ref::<std::io::Error>() {
                Some(error) if error.raw_os_error().is_some() => write!(f, "{error}")?,
                // `config` names the file here, and has not read it.
                Some(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    write!(f, "{error}")?
                }
                _ => f.write_str("it cannot be read")?,
            },
            // `Message` holds a text of serde, which quotes the value.
            _ => f.write_str("unknown key or invalid value, which is not shown here")?,
        }

        if let Some(key) = key {
            write!(f, " for key `{}`", key.escape_debug())?;
        }
        if let Some(origin) = origin {
            write!(f, " in {origin}")?;
        }
        Ok(())
    }
}

/// The line and the column at the head of the message of a TOML error. Only the
/// two numbers come out: the lines that follow quote the file.
fn position(message: &str) -> Option<(u64, u64)> {
    let (line, column) = message
        .lines()
        .next()?
        .strip_prefix("TOML parse error at line ")?
        .split_once(", column ")?;

    Some((line.parse().ok()?, column.parse().ok()?))
}

// -----------------------------------------------------------------------------
// helpers

/// Try to load Sōzu configuration from path
#[tracing::instrument]
pub fn try_from(path: &PathBuf) -> Result<Config, Error> {
    let file_config = config::Config::builder()
        .add_source(File::from(path.as_path()).required(true))
        .build()
        .map_err(|err| Error::Build(path.display().to_string(), err))?
        .try_deserialize()
        // Not every error of `config` names the file.
        .map_err(|error| {
            Error::Deserialize(ConfigError::At {
                error: Box::new(error),
                origin: Some(path.display().to_string()),
                key: None,
            })
        })?;

    let config_path = path
        .to_str()
        .ok_or_else(|| Error::PathIsInvalid(path.display().to_string()))?;

    ConfigBuilder::new(file_config, config_path)
        .into_config()
        .map_err(Error::Convert)
}

/// Find the command socket of a Sōzu that runs with this configuration.
///
/// A relative `command_socket` starts at the directory of the configuration
/// file, `path`, as it does for Sōzu: [`Config::command_socket_path`] says where
/// it is. That directory has to exist, the socket does not.
#[tracing::instrument(skip_all)]
pub fn canonicalize_command_socket(path: &Path, config: &Config) -> Result<PathBuf, Error> {
    if config.command_socket.starts_with('/') {
        return Ok(PathBuf::from(&config.command_socket));
    }

    let config_path = path
        .to_str()
        .ok_or_else(|| Error::PathIsInvalid(path.display().to_string()))?;

    Config {
        config_path: config_path.to_owned(),
        command_socket: config.command_socket.to_owned(),
        ..Config::default()
    }
    .command_socket_path()
    .map(PathBuf::from)
    .map_err(|err| Error::Canonicalize(std::io::Error::other(err)))
}
