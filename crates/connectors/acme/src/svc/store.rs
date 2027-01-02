//! # Store module
//!
//! This module keeps the key of the ACME account and the certificates on disk, for the
//! account of the connector only

use std::{
    fs::{self, DirBuilder, File, Permissions},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};

use instant_acme::AccountCredentials;
use sozu_command_lib::certificate::Fingerprint;
use tempfile::NamedTempFile;

use crate::svc::certificate::{self, Certificate};

/// The rights that the connector gives to a file and to a directory.
const FILE_MODE: u32 = 0o600;
const DIRECTORY_MODE: u32 = 0o700;

/// The rights of the group and of the other accounts, none of which a private key has.
pub(crate) const GROUP_AND_OTHERS: u32 = 0o077;
/// The rights of the accounts that are not in the group.
pub(crate) const OTHERS: u32 = 0o007;

/// Where the key of the account is.
const ACCOUNT: &str = "account.json";
/// Where the last certificate that Sōzu accepted is.
const ACCEPTED: &str = "certificates";
/// Where a new certificate is until Sōzu accepts it.
const OBTAINED: &str = "obtained";

// -----------------------------------------------------------------------------
// Error

/// No variant holds what is in a file: an error goes to the log.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to create directory '{0}', {1}")]
    CreateDirectory(PathBuf, io::Error),
    #[error("failed to read '{0}', {1}")]
    Read(PathBuf, io::Error),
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
    #[error("failed to write '{0}', {1}")]
    Write(PathBuf, io::Error),
    #[error("'{0}' is not the file of an ACME account, see line {1}, column {2}")]
    Account(PathBuf, usize, usize),
    #[error("'{0}' is not a certificate with its private key, {1}")]
    Certificate(PathBuf, certificate::Error),
    #[error("failed to serialize the ACME account")]
    Serialize,
}

// -----------------------------------------------------------------------------
// Store

/// The files of one ACME server: an account and a certificate of the staging server of
/// Let's Encrypt are worth nothing for the production one.
#[derive(Clone, Debug)]
pub struct Store {
    directory: PathBuf,
}

impl Store {
    /// Open the directory of the ACME server `url` in `state`, and create both if they
    /// are not there. Refuse what the connector has in `state`, for this ACME server and
    /// for the others, when another account has a right on it.
    pub fn open(state: &Path, url: &str) -> Result<Self, Error> {
        let directory = state.join(directory_name(url));
        DirBuilder::new()
            .recursive(true)
            .mode(DIRECTORY_MODE)
            .create(&directory)
            .map_err(|err| Error::CreateDirectory(directory.to_owned(), err))?;

        let mut paths = vec![state.to_owned()];
        for server in entries(state).filter(|path| path.is_dir()) {
            for certificates in [ACCEPTED, OBTAINED].map(|name| server.join(name)) {
                paths.extend(entries(&certificates));
                paths.push(certificates);
            }
            paths.extend([server.join(ACCOUNT), server]);
        }
        for path in paths {
            // One that is not there has no rights. What reads one that cannot be read gives
            // the error, which concerns one certificate.
            if let Ok(metadata) = fs::metadata(&path) {
                refuse_rights(&path, &metadata, GROUP_AND_OTHERS)?;
            }
        }
        Ok(Self { directory })
    }

    /// The ACME account, if there is one.
    pub fn account(&self) -> Result<Option<AccountCredentials>, Error> {
        let path = self.account_path();
        let Some(content) = read_private(&path, GROUP_AND_OTHERS)? else {
            return Ok(None);
        };
        // The error of `serde_json` quotes a value that has a wrong type, and the
        // private key is one of the values.
        serde_json::from_slice(&content)
            .map(Some)
            .map_err(|err| Error::Account(path, err.line(), err.column()))
    }

    pub fn save_account(&self, account: &AccountCredentials) -> Result<(), Error> {
        let text = serde_json::to_string_pretty(account).map_err(|_| Error::Serialize)?;
        self.write(&self.account_path(), &text)
    }

    /// The last certificate of this name that Sōzu accepted.
    pub fn accepted(&self, name: &str) -> Result<Option<Certificate>, Error> {
        read_certificate(self.accepted_path(name))
    }

    /// The certificate of this name that Sōzu has not accepted yet, if there is one.
    pub fn obtained(&self, name: &str) -> Result<Option<Certificate>, Error> {
        read_certificate(self.obtained_path(name))
    }

    /// Write a new certificate with its key, for [`Self::obtained`]. The one that Sōzu
    /// accepted before stays: Sōzu can refuse this one.
    ///
    /// `bundle` is what [`Certificate::bundle`] gives.
    pub fn save_certificate(&self, name: &str, bundle: &str) -> Result<(), Error> {
        self.write(&self.obtained_path(name), bundle)
    }

    /// Put the certificate that Sōzu accepted in the place of the one that it accepted
    /// before. Nothing changes when another one was obtained since.
    pub fn accept(&self, name: &str, fingerprint: &Fingerprint) -> Result<(), Error> {
        match self.obtained(name) {
            Ok(Some(certificate)) if certificate.fingerprint == *fingerprint => {}
            // It is in its place already.
            _ => return Ok(()),
        }

        let (from, to) = (self.obtained_path(name), self.accepted_path(name));
        create_parent(&to)
            .and_then(|()| fs::rename(&from, &to))
            .and_then(|()| sync_parent(&to))
            .and_then(|()| sync_parent(&from))
            .map_err(|err| Error::Write(to, err))
    }

    pub fn accepted_path(&self, name: &str) -> PathBuf {
        self.directory.join(ACCEPTED).join(format!("{name}.pem"))
    }

    pub fn obtained_path(&self, name: &str) -> PathBuf {
        self.directory.join(OBTAINED).join(format!("{name}.pem"))
    }

    fn account_path(&self) -> PathBuf {
        self.directory.join(ACCOUNT)
    }

    /// Put `content` in the file `path`, whole or not at all: it is written beside, then
    /// renamed. A crash leaves the former file, or the new one.
    fn write(&self, path: &Path, content: &str) -> Result<(), Error> {
        let failed = |err| Error::Write(path.to_owned(), err);
        let directory = path.parent().unwrap_or(&self.directory);
        create_parent(path).map_err(failed)?;

        let mut file = NamedTempFile::new_in(directory).map_err(failed)?;
        file.as_file()
            .set_permissions(Permissions::from_mode(FILE_MODE))
            .map_err(failed)?;
        file.write_all(content.as_bytes()).map_err(failed)?;
        file.as_file().sync_all().map_err(failed)?;
        file.persist(path).map_err(|err| failed(err.error))?;
        sync_parent(path).map_err(failed)
    }
}

// -----------------------------------------------------------------------------
// Helpers

/// The directory of an ACME server: its URL, with what a name of file does not have
/// replaced.
fn directory_name(url: &str) -> String {
    let url = url.strip_prefix("https://").unwrap_or(url);
    url.chars()
        .enumerate()
        .map(|(index, c)| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' => c,
            // `..` is another directory.
            '.' if index > 0 => c,
            _ => '_',
        })
        .collect()
}

/// What is in `directory`: nothing when it is not there.
fn entries(directory: &Path) -> impl Iterator<Item = PathBuf> {
    let entries = fs::read_dir(directory).into_iter().flatten().flatten();
    entries.map(|entry| entry.path())
}

fn create_parent(path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    DirBuilder::new()
        .recursive(true)
        .mode(DIRECTORY_MODE)
        .create(parent)
}

/// Make sure that a crash does not undo a rename to `path`, or from it.
fn sync_parent(path: &Path) -> io::Result<()> {
    path.parent().map_or(Ok(()), |parent| {
        File::open(parent).and_then(|directory| directory.sync_all())
    })
}

/// An error names the file, and says nothing of what it holds.
fn read_certificate(path: PathBuf) -> Result<Option<Certificate>, Error> {
    let Some(content) = read_private(&path, GROUP_AND_OTHERS)? else {
        return Ok(None);
    };
    // The bytes that are not UTF-8 are replaced: in a certificate, they stop
    // `Certificate::parse`.
    Certificate::parse(&String::from_utf8_lossy(&content))
        .map(Some)
        .map_err(|err| Error::Certificate(path, err))
}

/// Read a file that holds a secret, and refuse it when an account that must not read it
/// can: `refused` are the rights that it must not have. `None` when it is not there.
pub(crate) fn read_private(path: &Path, refused: u32) -> Result<Option<Vec<u8>>, Error> {
    let failed = |err| Error::Read(path.to_owned(), err);
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(failed(err)),
    };
    // The rights of the file that is read, and not of another one put in its place.
    refuse_rights(path, &file.metadata().map_err(failed)?, refused)?;

    let mut content = Vec::new();
    file.read_to_end(&mut content).map_err(failed)?;
    Ok(Some(content))
}

fn refuse_rights(path: &Path, metadata: &fs::Metadata, refused: u32) -> Result<(), Error> {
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

// -----------------------------------------------------------------------------
// Tests

#[cfg(test)]
mod tests {
    use std::{os::unix::fs::MetadataExt, time::SystemTime};

    use tempfile::TempDir;

    use super::*;
    use crate::svc::certificate::tests::{DAY, bundle};

    const URL: &str = "https://acme.example/directory";
    /// The key of the tests of `instant_acme`: it is public, and no account has it.
    const KEY: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgJVWC_QzOTCS5vtsJp2IG-UDc8cdDfeoKtxSZxaznM-mhRANCAAQenCPoGgPFTdPJ7VLLKt56RxPlYT1wNXnHc54PEyBg3LxKaH0-sJkX0mL8LyPEdsfL_Oz4TxHkWLJGrXVtNhfH";

    fn account() -> String {
        format!(r#"{{"id":"{URL}/1","key_pkcs8":"{KEY}","directory":"{URL}"}}"#)
    }

    /// A directory that does not exist yet, in one that goes with the test.
    fn state() -> (TempDir, PathBuf) {
        let parent = tempfile::tempdir().expect("a directory");
        let state = parent.path().join("state");
        (parent, state)
    }

    fn mode(path: &Path) -> u32 {
        let metadata = fs::metadata(path).expect("the metadata");
        metadata.permissions().mode() & 0o7777
    }

    fn pem() -> String {
        let now = SystemTime::now();
        bundle(&["example.com"], now, now + 90 * DAY)
    }

    /// A certificate that Sōzu accepted.
    fn save_accepted(store: &Store, name: &str) -> Certificate {
        let bundle = pem();
        let certificate = Certificate::parse(&bundle).expect("a certificate");
        store
            .save_certificate(name, &bundle)
            .and_then(|()| store.accept(name, &certificate.fingerprint))
            .expect("to save");
        certificate
    }

    /// Every file and every directory under `path`, `path` too.
    fn tree(path: &Path) -> Vec<PathBuf> {
        let mut found = vec![path.to_owned()];
        if path.is_dir() {
            for entry in fs::read_dir(path).expect("the entries") {
                found.extend(tree(&entry.expect("an entry").path()));
            }
        }
        found
    }

    #[test]
    fn what_the_store_writes_is_for_its_account_only() {
        let (_parent, state) = state();
        let store = Store::open(&state, URL).expect("a store");
        let credentials = serde_json::from_str(&account()).expect("an account");
        store.save_account(&credentials).expect("to save");
        save_accepted(&store, "example");
        let renewed = pem();
        store
            .save_certificate("example", &renewed)
            .expect("to save");

        let found = tree(&state);
        assert_eq!(found.len(), 7, "no temporary file is left: {found:?}");
        for path in found {
            let expected = if path.is_dir() { 0o700 } else { 0o600 };
            assert_eq!(mode(&path), expected, "{path:?}");
        }
        assert_eq!(
            store.obtained("example").expect("to read"),
            Certificate::parse(&renewed).ok()
        );
        assert!(store.account().expect("to read").is_some());
        assert_eq!(store.obtained("other").expect("to read"), None);
        assert_eq!(store.accepted("other").expect("to read"), None);
    }

    #[test]
    fn a_certificate_takes_the_place_of_the_former_one_once_it_is_accepted() {
        let (_parent, state) = state();
        let store = Store::open(&state, URL).expect("a store");
        let former = save_accepted(&store, "example");
        store.save_certificate("example", &pem()).expect("to save");
        let new = store.obtained("example").expect("to read").expect("one");
        assert_ne!(new, former);

        // What Sōzu accepts again when it restarts is not the new one.
        store
            .accept("example", &former.fingerprint)
            .expect("nothing to do");
        assert_eq!(store.accepted("example").expect("to read"), Some(former));
        assert_eq!(
            store.obtained("example").expect("to read").as_ref(),
            Some(&new)
        );

        for _ in 0..2 {
            store.accept("example", &new.fingerprint).expect("to move");
            assert_eq!(
                store.accepted("example").expect("to read").as_ref(),
                Some(&new)
            );
            assert_eq!(store.obtained("example").expect("to read"), None);
        }
    }

    #[test]
    fn what_other_accounts_can_read_is_refused() {
        let (_parent, state) = state();
        let store = Store::open(&state, URL).expect("a store");
        let credentials = serde_json::from_str(&account()).expect("an account");
        store.save_account(&credentials).expect("to save");
        save_accepted(&store, "example");
        store.save_certificate("example", &pem()).expect("to save");

        for (path, open) in [
            (state.to_owned(), 0o750),
            (state.to_owned(), 0o701),
            (store.directory.to_owned(), 0o711),
            (store.account_path(), 0o640),
            (store.account_path(), 0o604),
            (store.directory.join(ACCEPTED), 0o755),
            (store.accepted_path("example"), 0o644),
            (store.obtained_path("example"), 0o640),
        ] {
            let closed = mode(&path);
            fs::set_permissions(&path, Permissions::from_mode(open)).expect("to open");

            // The files of a former ACME server hold secrets too.
            let mut refusals = vec![
                Store::open(&state, URL).err(),
                Store::open(&state, "https://other.example/directory").err(),
            ];
            // They can change while the connector runs.
            if path.is_file() {
                refusals.push(match path {
                    _ if path == store.account_path() => store.account().err(),
                    _ if path == store.accepted_path("example") => store.accepted("example").err(),
                    _ => store.obtained("example").err(),
                });
            }

            for refusal in refusals {
                let Some(refusal @ Error::TooOpen { .. }) = refusal else {
                    panic!("{path:?} with {open:04o}: {refusal:?}");
                };
                let shown = refusal.to_string();
                assert!(shown.contains(&path.display().to_string()), "got {shown}");
                assert!(shown.contains(&format!("{open:04o}")), "got {shown}");
            }
            fs::set_permissions(&path, Permissions::from_mode(closed)).expect("to close");
        }
        assert!(Store::open(&state, URL).is_ok());
    }

    /// The account of the staging server and its certificates stay when the operator
    /// goes to the production one, and are not used there.
    #[test]
    fn each_acme_server_has_its_own_files() {
        let (_parent, state) = state();
        let staging = Store::open(&state, "https://staging.example/dir?a=../..").expect("one");
        staging
            .save_certificate("example", &pem())
            .expect("to save");

        let production = Store::open(&state, URL).expect("another one");

        assert_eq!(production.obtained("example").expect("to read"), None);
        assert!(staging.obtained("example").expect("to read").is_some());
        for store in [staging, production] {
            assert_eq!(store.directory.parent(), Some(state.as_path()));
        }
        assert_eq!(directory_name("https://.."), "_.");
    }

    /// `serde_json` quotes a value whose type is wrong.
    #[test]
    fn the_error_of_the_account_does_not_hold_its_key() {
        let (_parent, state) = state();
        let store = Store::open(&state, URL).expect("a store");

        for content in [
            account().replace("\"key_pkcs8\":", "\"id\":"),
            format!(r#"{{"id":"1","key_pkcs8":"{KEY}","directory":"{KEY}","urls":"{KEY}"}}"#),
            format!("\"{KEY}\""),
            format!("{} oops", account()),
        ] {
            store
                .write(&store.account_path(), &content)
                .expect("to write");

            let Err(error) = store.account() else {
                panic!("it is not an account: {content}");
            };

            for shown in [error.to_string(), format!("{error:?}")] {
                assert!(!shown.contains(&KEY[..16]), "got {shown}");
                assert!(shown.contains("account.json"), "got {shown}");
            }
        }
    }

    /// A power cut in the middle of a write must not cost the certificate: a write never
    /// touches the bytes of the former file.
    #[test]
    fn a_write_makes_another_file() {
        let (_parent, state) = state();
        let store = Store::open(&state, URL).expect("a store");
        let path = store.obtained_path("example");
        let former = pem();
        store.save_certificate("example", &former).expect("to save");
        let mut reader = File::open(&path).expect("to open");

        let new = pem();
        store.save_certificate("example", &new).expect("to save");

        let mut read = String::new();
        reader.read_to_string(&mut read).expect("to read");
        assert_eq!(read, former, "the file that was open is whole");
        assert_eq!(fs::read_to_string(&path).expect("to read"), new);
        assert_ne!(
            fs::metadata(&path).expect("the metadata").ino(),
            reader.metadata().expect("the metadata").ino()
        );
    }

    #[test]
    fn a_write_that_fails_leaves_the_former_file() {
        let (_parent, state) = state();
        let store = Store::open(&state, URL).expect("a store");
        let former = pem();
        store.save_certificate("example", &former).expect("to save");

        // A directory in place of the file: the rename is the step that fails.
        let taken = store.obtained_path("taken");
        fs::create_dir(&taken).expect("a directory");
        assert!(store.save_certificate("taken", &pem()).is_err());

        let directory = taken.parent().expect("a parent");
        let mut names: Vec<_> = fs::read_dir(directory)
            .expect("the entries")
            .map(|entry| entry.expect("an entry").file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["example.pem", "taken.pem"], "nothing else is left");
        assert_eq!(
            store.obtained("example").expect("to read"),
            Certificate::parse(&former).ok()
        );
    }
}
