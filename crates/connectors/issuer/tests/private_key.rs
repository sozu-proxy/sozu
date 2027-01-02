//! The private keys are in the hands of one module, so that whoever reviews a change of the issuer
//! knows where to look.

use std::{collections::BTreeSet, fs, path::Path};

use proc_macro2::{TokenStream, TokenTree};

/// What opens a private key, or reads a file that only the issuer reads.
const KEYS: [&str; 3] = ["PrivateKey", "KeyPair", "read_private"];

fn identifiers(tokens: TokenStream, found: &mut BTreeSet<String>) {
    for tree in tokens {
        match tree {
            TokenTree::Group(group) => identifiers(group.stream(), found),
            TokenTree::Ident(identifier) => drop(found.insert(identifier.to_string())),
            TokenTree::Punct(_) | TokenTree::Literal(_) => {}
        }
    }
}

fn sources(directory: &Path, found: &mut Vec<(String, BTreeSet<String>)>) {
    for entry in fs::read_dir(directory).expect("a directory") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            sources(&path, found);
            continue;
        }
        let text = fs::read_to_string(&path).expect("a source");
        let mut names = BTreeSet::new();
        // Without its comments, which may name anything.
        identifiers(text.parse().expect("Rust"), &mut names);
        let file = path.strip_prefix(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
        found.push((file.expect("in src").display().to_string(), names));
    }
}

/// `keys.rs` reads and draws the private keys. `ca.rs` gets the one of the authority for the time
/// of a signature, and reads the certificate next to it. `journal.rs` reads where its file ends.
///
/// TO SEE THIS RED: read `root-1.key` from any other module.
#[test]
fn one_module_opens_the_private_keys() {
    let mut files = Vec::new();
    sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    let naming = |name: &str| {
        let mut files: Vec<_> = (files.iter())
            .filter(|(_, names)| names.contains(name))
            .map(|(file, _)| file.as_str())
            .collect();
        files.sort_unstable();
        files
    };
    assert!(files.len() > 10, "{} files: are they read?", files.len());
    assert_eq!(
        KEYS.map(naming),
        [
            vec!["issuer/keys.rs"],
            vec!["issuer/ca.rs", "issuer/keys.rs"],
            vec![
                "issuer/ca.rs",
                "issuer/files.rs",
                "issuer/journal.rs",
                "issuer/keys.rs"
            ],
        ]
    );
}
