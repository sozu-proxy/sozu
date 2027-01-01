//! # Journal module
//!
//! The one file that says what was signed, revoked and refused: a line for each transaction, and
//! nothing is ever changed in it.
//!
//! A line is on the disk before the token that it names leaves the issuer. So a token that somebody
//! holds can always be revoked, unless an older copy of the journal took the place of this one,
//! which `issuer restore` is for.
//!
//! A second file says where the journal ended after its last line. An older copy of the journal does
//! not go that far, and somebody who puts one back has no reason to put this file with it.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use data_encoding::HEXLOWER;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::issuer::{
    files,
    registry::{Change, Registry},
};

const FILE: &str = "journal.jsonl";
const HEAD: &str = "journal.head";

/// No variant holds what a line says: it has the raw identifiers of the tokens.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error(transparent)]
    File(#[from] files::Error),
    #[error("failed to read the journal '{0}', {1}")]
    Read(PathBuf, io::Error),
    #[error("failed to write the journal '{0}', {1}: nothing was signed nor revoked")]
    Write(PathBuf, io::Error),
    #[error("the journal '{0}' is damaged at line {1}: restore a copy, then run `issuer restore`")]
    Damaged(PathBuf, usize),
    #[error(
        "the journal '{0}' is not what the issuer wrote, without being shorter: something changed it, or \
         it is a copy from before a restoration. Put another copy in its place, then run `issuer restore`"
    )]
    Changed(PathBuf),
    #[error("the journal '{0}' is empty: `issuer init` did not end")]
    Empty(PathBuf),
    #[error(
        "{0}. The journal has the line of this command: an account is open or closed and a token is \
         revoked as it asked, and nobody has what it signed. Make room on the disk, then ask for that \
         again, with `issuer account renew` for an account"
    )]
    Unfinished(files::Error),
    #[error("a mistake of the issuer: it tried to write a line that contradicts its journal")]
    Contradiction,
}

/// One transaction.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Line {
    /// Seconds since the Unix epoch.
    at: u64,
    changes: Vec<Change>,
}

/// Where the journal ended after a line, and all that it held.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Head {
    length: u64,
    /// SHA-256 of the journal up to there.
    digest: String,
}

impl Head {
    fn of(journal: &[u8]) -> Self {
        Self {
            length: journal.len() as u64,
            digest: HEXLOWER.encode(&Sha256::digest(journal)),
        }
    }

    /// Whether this journal is the one that ended there, or goes on from it.
    fn is_in(&self, journal: &[u8]) -> bool {
        let start = usize::try_from(self.length).ok();
        let start = start.and_then(|length| journal.get(..length));
        start.is_some_and(|start| *self == Self::of(start))
    }
}

/// What a transaction gives back: what it writes, and its answer.
pub(super) type Decision<T, E> = Result<(Vec<Change>, T), E>;

#[derive(Clone, Debug)]
pub(super) struct Journal {
    path: PathBuf,
    head: PathBuf,
}

/// What a journal holds.
struct Content {
    registry: Registry,
    /// Its whole lines.
    text: Vec<u8>,
    head: Option<Head>,
}

impl Journal {
    pub(super) fn new(directory: &Path) -> Self {
        Self {
            path: directory.join(FILE),
            head: directory.join(HEAD),
        }
    }

    /// Creates the journal with its first line.
    pub(super) fn create(&self, at: u64, changes: Vec<Change>) -> Result<Registry, Error> {
        let registry = after(None, at, &changes)?;
        let line = encode(at, changes)?;
        // The journal comes last: without it, no command takes the directory.
        self.write_head(&Head::of(&line))?;
        files::write_new(&self.path, &line)?;
        Ok(registry)
    }

    /// What the issuer knows now.
    pub(super) fn read(&self) -> Result<Registry, Error> {
        let file = self.open()?;
        (file.lock_shared()).map_err(|err| Error::Read(self.path.to_owned(), err))?;
        Ok(self.content(&file)?.registry)
    }

    /// Reads the journal, decides, and writes what was decided, while no other process can do the
    /// same. The answer comes once the line is on the disk, and nothing is written when `decide`
    /// fails, unless `to_note` has something to say of the error.
    pub(super) fn transaction<T, E: From<Error>>(
        &self,
        at: u64,
        decide: impl FnOnce(&Registry) -> Decision<T, E>,
        to_note: impl FnOnce(&E) -> Option<Change>,
    ) -> Result<T, E> {
        let file = self.open()?;
        (file.lock()).map_err(|err| Error::Write(self.path.to_owned(), err))?;
        let content = self.content(&file)?;
        let end = Head::of(&content.text);
        if !content.registry.older_copy && content.head.as_ref() != Some(&end) {
            // The last transaction could not write it. Another one would be one more that a copy of
            // the journal can forget without a sign.
            self.write_head(&end)?;
        }
        match decide(&content.registry) {
            Ok((changes, answer)) => {
                self.append(&file, content, at, changes)?;
                Ok(answer)
            }
            Err(error) => {
                if let Some(change) = to_note(&error) {
                    self.append(&file, content, at, vec![change])?;
                }
                Err(error)
            }
        }
    }

    fn open(&self) -> Result<File, Error> {
        let failed = |err| Error::Read(self.path.to_owned(), err);
        let file = (OpenOptions::new().read(true).append(true))
            .open(&self.path)
            .map_err(failed)?;
        files::refuse_rights(&self.path, &file.metadata().map_err(failed)?)?;
        Ok(file)
    }

    fn content(&self, mut file: &File) -> Result<Content, Error> {
        let mut text = Vec::new();
        file.read_to_end(&mut text)
            .map_err(|err| Error::Read(self.path.to_owned(), err))?;
        // A line without its end is a transaction that a crash stopped. Nobody got its answer.
        text.truncate((text.iter().rposition(|byte| *byte == b'\n')).map_or(0, |last| last + 1));
        let mut registry = None;
        for (index, line) in text.split_inclusive(|b| *b == b'\n').enumerate() {
            let damaged = || Error::Damaged(self.path.to_owned(), index + 1);
            let line: Line = serde_json::from_slice(line).map_err(|_| damaged())?;
            registry = Some(after(registry.take(), line.at, &line.changes).map_err(|_| damaged())?);
        }
        let mut registry = registry.ok_or_else(|| Error::Empty(self.path.to_owned()))?;
        registry.check_invariants();
        let head = self.read_head();
        registry.older_copy = match &head {
            Some(head) if head.is_in(&text) => false,
            // `issuer restore` would take what changed for the truth.
            Some(head) if text.len() as u64 >= head.length => {
                return Err(Error::Changed(self.path.to_owned()));
            }
            _ => true,
        };
        Ok(Content {
            registry,
            text,
            head,
        })
    }

    /// Without this file, or with one that says nothing, the journal counts as an older copy.
    fn read_head(&self) -> Option<Head> {
        let text = files::read_private(&self.head).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn write_head(&self, head: &Head) -> Result<(), Error> {
        let text = serde_json::to_vec(head).map_err(|_| Error::Contradiction)?;
        Ok(files::write_over(&self.head, &text)?)
    }

    /// Writes one line at the end, and waits for the disk.
    fn append(
        &self,
        mut file: &File,
        content: Content,
        at: u64,
        changes: Vec<Change>,
    ) -> Result<(), Error> {
        if changes.is_empty() {
            return Ok(());
        }
        if content.registry.older_copy && content.head.is_some() {
            // With this line and the next ones, an older copy can be as long as the journal was.
            files::remove(&self.head)?;
        }
        // A line that the next command could not read would stop the issuer.
        let registry = after(Some(content.registry), at, &changes)?;
        registry.check_invariants();
        let line = encode(at, changes)?;
        let mut text = content.text;
        let length = text.len() as u64;
        (file.set_len(length))
            .and_then(|()| file.write_all(&line))
            .and_then(|()| file.sync_all())
            .map_err(|err| {
                // Whoever asked gets an error, so the next one must not see the line. What is left
                // of it if this fails too has no end, or names a token that nobody has.
                let _ = file.set_len(length);
                Error::Write(self.path.to_owned(), err)
            })?;
        // As long as it is an older copy, it has to stay one for the next command.
        if registry.older_copy {
            return Ok(());
        }
        text.extend(line);
        (self.write_head(&Head::of(&text))).map_err(|error| match error {
            Error::File(error) => Error::Unfinished(error),
            other => other,
        })
    }
}

fn encode(at: u64, changes: Vec<Change>) -> Result<Vec<u8>, Error> {
    let mut line = serde_json::to_vec(&Line { at, changes }).map_err(|_| Error::Contradiction)?;
    debug_assert!(!line.contains(&b'\n'), "JSON writes a line feed as `\\n`");
    line.push(b'\n');
    Ok(line)
}

/// The registry once it has these changes.
fn after(registry: Option<Registry>, at: u64, changes: &[Change]) -> Result<Registry, Error> {
    let contradiction = |_| Error::Contradiction;
    let (mut registry, rest) = match registry {
        Some(registry) => (registry, changes),
        None => {
            let (first, rest) = changes.split_first().ok_or(Error::Contradiction)?;
            (Registry::first(at, first).map_err(contradiction)?, rest)
        }
    };
    for change in rest {
        registry.apply(at, change).map_err(contradiction)?;
    }
    Ok(registry)
}
