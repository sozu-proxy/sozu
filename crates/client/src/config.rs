//! # Configuration module
//!
//! This module provides helpers to load Sōzu configuration

use std::path::{Path, PathBuf};

use config::{ConfigError, File};
use sozu_command_lib::config::{Config, ConfigBuilder, ConfigError as ConfigBuilderError};

// -----------------------------------------------------------------------------
// Error

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to load configuration from path '{0}', {1}")]
    Build(String, ConfigError),
    #[error("failed to deserialize configuration keys-values into internal structure, {0}")]
    Deserialize(ConfigError),
    #[error("failed to convert configuration into internal representation structure, {0}")]
    Convert(ConfigBuilderError),
    #[error("failed to convert path to utf-8 string, there is incompatibility, {0}")]
    PathIsInvalid(String),
    #[error("failed to canonicalize the command socket path, {0}")]
    Canonicalize(std::io::Error),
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
        .map_err(Error::Deserialize)?;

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
