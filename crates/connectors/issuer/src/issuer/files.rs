//! # Files module
//!
//! What the issuer keeps is for its own account, and what it gives is written whole or not at all.

use std::{
    fs::{self, DirBuilder, File, Permissions},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

use nix::unistd::geteuid;
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

const FILE_MODE: u32 = 0o600;
const DIRECTORY_MODE: u32 = 0o700;

/// The rights of the group and of the other accounts, none of which a private key has.
const GROUP_AND_OTHERS: u32 = 0o077;

/// Their rights to write, which the directory of a machine does not have either.
const WRITERS: u32 = 0o022;

/// The longest file that somebody gives to a command: a revocation list of 4096 blocks, in
/// base64url. A certificate request and a token are far shorter.
const MAX_INPUT: u64 = 1024 * 1024;

/// No variant holds what is in a file.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to read '{0}', {1}")]
    Read(PathBuf, io::Error),
    #[error("failed to write '{0}', {1}")]
    Write(PathBuf, io::Error),
    #[error("failed to create the directory '{0}', {1}")]
    CreateDirectory(PathBuf, io::Error),
    #[error(
        "other accounts can use '{path}', whose mode is {mode:04o}: \
         remove their rights with `chmod {}`",
        if *.is_directory { "700" } else { "600" }
    )]
    TooOpen {
        path: PathBuf,
        mode: u32,
        is_directory: bool,
    },
    #[error(
        "'{path}' belongs to the account {owner}, and this one is {me}: run the issuer as its owner"
    )]
    OtherOwner { path: PathBuf, owner: u32, me: u32 },
    #[error("'{0}' is there already: give another name, or remove it first")]
    AlreadyThere(PathBuf),
    #[error("'{0}' is not a regular file, and a token replaces nothing else")]
    NotAFile(PathBuf),
    #[error("'{0}' is longer than what the issuer reads")]
    TooLong(PathBuf),
    #[error("'{0}' is not text")]
    NotText(PathBuf),
    #[error("'{0}' is in the directory of the issuer, where a command writes nothing for somebody")]
    Inside(PathBuf),
    #[error("'{0}' goes back, with `..`, from a directory that does not exist")]
    GoesBack(PathBuf),
}

pub(crate) fn create_directory(path: &Path) -> Result<(), Error> {
    DirBuilder::new()
        .recursive(true)
        .mode(DIRECTORY_MODE)
        .create(path)
        .map_err(|err| Error::CreateDirectory(path.to_owned(), err))
}

/// Creates a directory for what a machine gets, or takes the one that is there when nobody else can
/// write in it: they would put their own authority in the place of this one.
pub(crate) fn create_directory_for_others(path: &Path) -> Result<(), Error> {
    create_directory(path)?;
    let metadata = fs::metadata(path).map_err(|err| Error::Read(path.to_owned(), err))?;
    refuse_modes(path, &metadata, WRITERS)
}

/// The directory itself when a link leads to it: the rights of a link say nothing.
pub(super) fn resolve(path: &Path) -> Result<PathBuf, Error> {
    fs::canonicalize(path).map_err(|err| Error::Read(path.to_owned(), err))
}

/// Refuses a file that a command would write in `directory`, the one of the issuer. It could take
/// the place of a key. What does not exist yet is looked for from the first directory that does.
pub(super) fn refuse_inside(directory: &Path, path: &Path) -> Result<(), Error> {
    let absolute = std::path::absolute(path).map_err(|err| Error::Read(path.to_owned(), err))?;
    let real = |ancestor: &Path| Some((ancestor.to_owned(), fs::canonicalize(ancestor).ok()?));
    let Some((ancestor, real)) = absolute.ancestors().find_map(real) else {
        return Ok(());
    };
    // Nobody knows where `missing/..` leads before `missing` is there.
    let missing = absolute.strip_prefix(&ancestor).unwrap_or(&absolute);
    if missing
        .components()
        .any(|part| part == Component::ParentDir)
    {
        return Err(Error::GoesBack(path.to_owned()));
    }
    if real.starts_with(directory) {
        return Err(Error::Inside(path.to_owned()));
    }
    Ok(())
}

pub(super) fn is_empty(directory: &Path) -> Result<bool, Error> {
    let entries = fs::read_dir(directory);
    let mut entries = entries.map_err(|err| Error::Read(directory.to_owned(), err))?;
    Ok(entries.next().is_none())
}

/// Refuses a file or a directory on which another account has a right. Its owner always has one:
/// root would otherwise sign with a key that another account put there.
pub(super) fn refuse_rights(path: &Path, metadata: &fs::Metadata) -> Result<(), Error> {
    refuse_modes(path, metadata, GROUP_AND_OTHERS)
}

fn refuse_modes(path: &Path, metadata: &fs::Metadata, refused: u32) -> Result<(), Error> {
    refuse_owner(path, metadata.uid(), geteuid().as_raw())?;
    let mode = metadata.permissions().mode() & 0o7777;
    if mode & refused == 0 {
        return Ok(());
    }
    Err(Error::TooOpen {
        path: path.to_owned(),
        mode,
        is_directory: metadata.is_dir(),
    })
}

fn refuse_owner(path: &Path, owner: u32, me: u32) -> Result<(), Error> {
    if owner == me {
        return Ok(());
    }
    Err(Error::OtherOwner {
        path: path.to_owned(),
        owner,
        me,
    })
}

/// Refuses the directory of the issuer, and all that it holds, when another account has a right on
/// any of it. It is checked before anything is read. `directory` comes from [`resolve`].
pub(super) fn refuse_rights_under(directory: &Path) -> Result<(), Error> {
    let failed = |err| Error::Read(directory.to_owned(), err);
    refuse_rights(directory, &fs::metadata(directory).map_err(failed)?)?;
    for entry in fs::read_dir(directory).map_err(failed)? {
        let path = entry.map_err(failed)?.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            // What another command was writing has its name now.
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => return Err(Error::Read(path, err)),
        };
        if metadata.is_dir() {
            refuse_rights_under(&path)?;
        } else if !metadata.is_symlink() {
            // What reads the target of a link checks the rights of the target.
            refuse_rights(&path, &metadata)?;
        }
    }
    Ok(())
}

/// Reads a file of the issuer. The rights are those of the file that is read, and not of another
/// one put in its place.
pub(super) fn read_private(path: &Path) -> Result<Zeroizing<String>, Error> {
    let failed = |err| Error::Read(path.to_owned(), err);
    let mut file = File::open(path).map_err(failed)?;
    refuse_rights(path, &file.metadata().map_err(failed)?)?;
    // Made long enough first: a buffer that grows leaves copies of a key behind.
    let length = file.metadata().map_err(failed)?.len();
    let capacity = usize::try_from(length).unwrap_or_default() + 1;
    let mut content = Zeroizing::new(String::with_capacity(capacity));
    file.read_to_string(&mut content).map_err(failed)?;
    Ok(content)
}

/// Writes a new file of the issuer, and never over another one: it could be the key that signed
/// every token.
pub(super) fn write_new(path: &Path, content: &[u8]) -> Result<(), Error> {
    let delivery = Delivery::new_file(path)?;
    delivery.deliver(content)
}

/// Writes a file of the issuer over the former one.
pub(super) fn write_over(path: &Path, content: &[u8]) -> Result<(), Error> {
    Delivery::replacing(path)?.deliver(content)
}

/// Removes a file of the issuer, and waits for the disk.
pub(super) fn remove(path: &Path) -> Result<(), Error> {
    (fs::remove_file(path))
        .and_then(|()| path.parent().map_or(Ok(()), sync_directory))
        .map_err(|err| Error::Write(path.to_owned(), err))
}

/// Reads a file that somebody gives to a command.
pub(crate) fn read_input(path: &Path) -> Result<String, Error> {
    let failed = |err| Error::Read(path.to_owned(), err);
    let mut content = Vec::new();
    (File::open(path).map_err(failed)?)
        .take(MAX_INPUT + 1)
        .read_to_end(&mut content)
        .map_err(failed)?;
    if content.len() as u64 > MAX_INPUT {
        return Err(Error::TooLong(path.to_owned()));
    }
    // The error of the library holds the bytes of the file.
    String::from_utf8(content).map_err(|_| Error::NotText(path.to_owned()))
}

/// A file that a command will write, prepared before the issuer signs anything: a directory where
/// nobody can write is found out before there is a token to lose.
#[derive(Debug)]
pub(crate) struct Delivery {
    path: PathBuf,
    file: NamedTempFile,
    replace: bool,
}

impl Delivery {
    /// Nothing may be at this path.
    pub(crate) fn new_file(path: &Path) -> Result<Self, Error> {
        Self::prepare(path, false)
    }

    /// The file takes the place of the one that is there, as for a token that is renewed.
    pub(crate) fn replacing(path: &Path) -> Result<Self, Error> {
        Self::prepare(path, true)
    }

    fn prepare(path: &Path, replace: bool) -> Result<Self, Error> {
        let failed = |err| Error::Write(path.to_owned(), err);
        match fs::symlink_metadata(path) {
            // A rename would put the token in the place of `/dev/stdout`, or of a link.
            Ok(metadata) if !metadata.is_file() => return Err(Error::NotAFile(path.to_owned())),
            Ok(_) if !replace => return Err(Error::AlreadyThere(path.to_owned())),
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(failed(err)),
        }
        let file = NamedTempFile::new_in(parent(path)).map_err(failed)?;
        (file
            .as_file()
            .set_permissions(Permissions::from_mode(FILE_MODE)))
        .map_err(failed)?;
        Ok(Self {
            path: path.to_owned(),
            file,
            replace,
        })
    }

    /// Writes the content, then gives the file its name.
    pub(crate) fn deliver(mut self, content: &[u8]) -> Result<(), Error> {
        let failed = |err| Error::Write(self.path.to_owned(), err);
        self.file.write_all(content).map_err(failed)?;
        self.file.as_file().sync_all().map_err(failed)?;
        let named = if self.replace {
            self.file.persist(&self.path)
        } else {
            self.file.persist_noclobber(&self.path)
        };
        named.map_err(|err| match err.error.kind() {
            ErrorKind::AlreadyExists => Error::AlreadyThere(self.path.to_owned()),
            _ => failed(err.error),
        })?;
        sync_directory(parent(&self.path)).map_err(failed)
    }
}

/// The directory of a path: the current one for a bare name.
fn parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Makes sure that a crash does not undo what was created or renamed in a directory.
pub(super) fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test that is not root cannot give a file to another account.
    ///
    /// TO SEE THIS RED: accept root in `refuse_owner`.
    #[test]
    fn the_owner_alone_uses_its_issuer() {
        let path = Path::new("state");
        assert!(refuse_owner(path, 990, 990).is_ok());
        for (owner, me) in [(990, 0), (0, 990), (991, 990)] {
            let refused = refuse_owner(path, owner, me).expect_err("another account");
            assert!(matches!(refused, Error::OtherOwner { .. }), "{refused}");
        }
    }
}
