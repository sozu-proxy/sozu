//! The edits an intermediary makes to the header section of a message, between
//! its parser and its converter.
//!
//! [`HeaderEdit`] and [`edit_response_head`] are for the fields that a policy
//! adds, replaces or hides on every response. [`remove_headers`] and
//! [`insert_headers`] are what they are made of, for an edit that needs more.

use crate::{
    field::compare_no_case, response::holds_interim_head, AsBuffer, Block, Flags, Kawa, Pair, Store,
};

/// How [`apply_response_header_edits`] applies one [`HeaderEdit`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HeaderEditMode {
    /// Add the field after those of the header section. An empty value removes
    /// every field of that name instead, like the `del-header` of HAProxy.
    #[default]
    Append,
    /// Add the field, unless the message already has one of that name, in any
    /// case: the message of the peer wins over the policy. For a field that may
    /// appear once, such as `Strict-Transport-Security` (RFC 6797 §6.1).
    SetIfAbsent,
    /// Remove every field of that name, then add this one: the policy wins over
    /// the message of the peer.
    Set,
}

/// One edit of a header section: a field, and how to apply it.
#[derive(Debug, Clone)]
pub struct HeaderEdit {
    pub key: Vec<u8>,
    pub val: Vec<u8>,
    pub mode: HeaderEditMode,
}

impl HeaderEdit {
    /// Whether this edit removes the fields of its name that the message has.
    fn removes(&self) -> bool {
        match self.mode {
            HeaderEditMode::Set => true,
            HeaderEditMode::Append => self.val.is_empty(),
            HeaderEditMode::SetIfAbsent => false,
        }
    }
}

/// Run the edits of a response on the head waiting in `kawa`, if there is one.
///
/// They are drained by the head of the response, so it carries them exactly
/// once. A backend may send any number of interim (1xx) heads first (RFC
/// 9110 §15.2), and each goes through the same write path. An interim head
/// is stripped of the headers the edits remove or replace, since a header
/// the operator hides stays hidden, but takes none of the ones they add, and
/// leaves the edits in place: spent on a 103, they decorated the 103 and the
/// response went out without them.
///
/// Without a head in `blocks` there is nothing to edit yet: the edits are
/// there as soon as the request is routed, and the write path may run before
/// the backend has answered.
pub fn edit_response_head<T: AsBuffer>(kawa: &mut Kawa<T>, edits: &mut Vec<HeaderEdit>) {
    if edits.is_empty() || end_of_headers_index(kawa).is_none() {
        return;
    }
    if holds_interim_head(kawa) {
        remove_edited_headers(kawa, edits);
        debug_assert!(!edits.is_empty(), "an interim head must leave the edits");
    } else {
        apply_response_header_edits(kawa, &std::mem::take(edits));
        debug_assert!(edits.is_empty(), "the final head must drain the edits");
    }
}

/// Apply `edits` to the response in `kawa`, just before [`Kawa::prepare`].
///
/// Every removal comes first, then the fields are added in the order of
/// `edits`, at the end of the header section. Whether a field is absent, for
/// [`HeaderEditMode::SetIfAbsent`], is asked of the response before any edit: a
/// sibling edit that removes or adds a field of that name does not count.
pub fn apply_response_header_edits<T: AsBuffer>(kawa: &mut Kawa<T>, edits: &[HeaderEdit]) {
    if edits.is_empty() {
        return;
    }
    let added = edits
        .iter()
        .filter(|edit| match edit.mode {
            HeaderEditMode::Append => !edit.val.is_empty(),
            HeaderEditMode::SetIfAbsent => kawa.header(&edit.key).is_none(),
            HeaderEditMode::Set => true,
        })
        .map(|edit| Pair {
            key: Store::from_slice(&edit.key),
            val: Store::from_slice(&edit.val),
        })
        .collect();
    remove_edited_headers(kawa, edits);
    insert_headers(kawa, added);
}

/// Remove from `kawa` every header the edits delete, or replace with a value
/// of their own.
fn remove_edited_headers<T: AsBuffer>(kawa: &mut Kawa<T>, edits: &[HeaderEdit]) {
    if edits.iter().any(HeaderEdit::removes) {
        remove_headers(kawa, |name| {
            edits
                .iter()
                .any(|edit| edit.removes() && compare_no_case(&edit.key, name))
        });
    }
}

/// Remove from `kawa` the fields whose name `removed` accepts. An elided field
/// has no name: it stays where it is, and no converter writes it.
pub fn remove_headers<T: AsBuffer>(kawa: &mut Kawa<T>, removed: impl Fn(&[u8]) -> bool) {
    let buf = kawa.storage.buffer();
    kawa.blocks.retain(|block| match block {
        Block::Header(header) if !header.is_elided() => !removed(header.key.data(buf)),
        _ => true,
    });
}

/// Add `headers`, in order, at the end of the header section of `kawa`: before
/// the block that closes it, so that they are neither body nor trailers.
///
/// Before [`crate::h1::ParserCallbacks::on_headers`] returns, the section is not
/// closed yet: they go after the last block.
pub fn insert_headers<T: AsBuffer>(kawa: &mut Kawa<T>, headers: Vec<Pair>) {
    let end = end_of_headers_index(kawa).unwrap_or(kawa.blocks.len());
    for (offset, header) in headers.into_iter().enumerate() {
        kawa.blocks.insert(end + offset, Block::Header(header));
    }
}

/// The place of the block that closes the header section in `kawa.blocks`, if
/// it is there: a header added after it would be body, chunk or trailer.
pub fn end_of_headers_index<T: AsBuffer>(kawa: &Kawa<T>) -> Option<usize> {
    kawa.blocks.iter().position(|block| {
        matches!(
            block,
            Block::Flags(Flags {
                end_header: true,
                ..
            })
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{h1, Buffer, Kind, SliceBuffer, StatusLine, Version};

    fn make_kawa(buf: &mut [u8]) -> Kawa<SliceBuffer<'_>> {
        Kawa::new(Kind::Response, Buffer::new(SliceBuffer(buf)))
    }

    fn pretty_blocks<T: AsBuffer>(kawa: &Kawa<T>) -> Vec<(Vec<u8>, Vec<u8>)> {
        let buf = kawa.storage.buffer();
        kawa.blocks
            .iter()
            .filter_map(|b| {
                if let Block::Header(Pair { key, val }) = b {
                    if matches!(key, Store::Empty) {
                        Some((b"<elided>".to_vec(), b"".to_vec()))
                    } else {
                        Some((key.data(buf).to_vec(), val.data(buf).to_vec()))
                    }
                } else {
                    None
                }
            })
            .collect()
    }

    fn edit(key: &str, val: &str, mode: HeaderEditMode) -> HeaderEdit {
        HeaderEdit {
            key: key.as_bytes().to_vec(),
            val: val.as_bytes().to_vec(),
            mode,
        }
    }

    /// The headers of `head` once `edits` have run on it, as the client reads
    /// them.
    fn edited(head: &str, edits: &mut Vec<HeaderEdit>) -> Vec<String> {
        let mut buf = [0; 512];
        let mut kawa = make_kawa(&mut buf);
        kawa.storage.space()[..head.len()].copy_from_slice(head.as_bytes());
        kawa.storage.fill(head.len());
        h1::parse(&mut kawa, &mut h1::NoCallbacks);
        edit_response_head(&mut kawa, edits);
        pretty_blocks(&kawa)
            .into_iter()
            .map(|(key, val)| {
                format!(
                    "{}: {}",
                    String::from_utf8_lossy(&key),
                    String::from_utf8_lossy(&val)
                )
            })
            .collect()
    }

    /// Whether a field is absent is asked of the response the backend sent, not
    /// of what the other edits make of it, whatever their order.
    #[test]
    fn a_sibling_edit_does_not_change_what_is_absent() {
        let head = "HTTP/1.1 200 OK\r\nX-A: theirs\r\nContent-Length: 0\r\n\r\n";
        let guarded = |key| edit(key, "guarded", HeaderEditMode::SetIfAbsent);
        for (sibling, headers) in [
            (
                edit("x-a", "", HeaderEditMode::Append),
                &["Content-Length: 0", "x-b: guarded"][..],
            ),
            (
                edit("x-b", "ours", HeaderEditMode::Append),
                &[
                    "X-A: theirs",
                    "Content-Length: 0",
                    "x-b: ours",
                    "x-b: guarded",
                ],
            ),
            (
                edit("x-a", "ours", HeaderEditMode::Set),
                &["Content-Length: 0", "x-a: ours", "x-b: guarded"],
            ),
        ] {
            let mut edits = vec![sibling, guarded("x-a"), guarded("X-A"), guarded("x-b")];
            assert_eq!(edited(head, &mut edits), headers);
        }
    }

    /// An edit that removes nothing leaves the fields of its name alone when
    /// another edit removes those of another name.
    #[test]
    fn an_edit_removes_only_the_fields_of_its_own_name() {
        let head = "HTTP/1.1 200 OK\r\nX-A: 1\r\nX-B: 2\r\nX-C: 3\r\n\r\n";
        let mut edits = vec![
            edit("x-a", "ours", HeaderEditMode::Append),
            edit("x-b", "", HeaderEditMode::Append),
            edit("x-c", "ours", HeaderEditMode::SetIfAbsent),
        ];
        assert_eq!(edited(head, &mut edits), ["X-A: 1", "X-C: 3", "x-a: ours"]);
    }

    /// A field added to a response whose body and trailers are already queued
    /// is a header: it goes in the header section, and is written there.
    #[test]
    fn an_added_header_is_neither_body_nor_trailer() {
        let mut buf = [0; 512];
        let mut kawa = make_kawa(&mut buf);
        let wire =
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\nX-Sum: 1\r\n\r\n";
        kawa.storage.space()[..wire.len()].copy_from_slice(wire.as_bytes());
        kawa.storage.fill(wire.len());
        h1::parse(&mut kawa, &mut h1::NoCallbacks);
        assert!(kawa.is_terminated());
        let edits = [
            edit("x-a", "1", HeaderEditMode::Append),
            edit("x-b", "2", HeaderEditMode::Set),
        ];
        apply_response_header_edits(&mut kawa, &edits);
        kawa.prepare(&mut h1::BlockConverter);
        let written: Vec<u8> = kawa.as_io_slice().iter().flat_map(|s| s.to_vec()).collect();
        assert_eq!(
            String::from_utf8(written).unwrap(),
            wire.replacen("\r\n\r\n", "\r\nx-a: 1\r\nx-b: 2\r\n\r\n", 1)
        );
    }

    /// The edits that add a header wait for the response, whatever the number
    /// of interim heads before it, and run on it once. Those that remove or
    /// replace one run on every head.
    #[test]
    fn response_edits_wait_for_the_final_head_but_hide_headers_on_every_one() {
        let edits = [
            edit(
                "strict-transport-security",
                "max-age=1",
                HeaderEditMode::SetIfAbsent,
            ),
            edit("x-added", "yes", HeaderEditMode::Append),
            edit("x-hidden", "", HeaderEditMode::Append),
            edit("x-replaced", "ours", HeaderEditMode::Set),
        ];
        let backend = "X-Hidden: secret\r\nX-Replaced: theirs\r\nX-Kept: a\r\n\r\n";
        for status in [101, 200, 204, 304, 503] {
            let mut stash = edits.to_vec();
            for interim in [100, 102, 103, 199] {
                assert_eq!(
                    edited(&format!("HTTP/1.1 {interim} Wait\r\n{backend}"), &mut stash),
                    ["X-Kept: a"],
                    "{interim}"
                );
                assert_eq!(stash.len(), edits.len(), "{interim} spent the edits");
            }
            assert_eq!(
                edited(&format!("HTTP/1.1 {status} Done\r\n{backend}"), &mut stash),
                [
                    "X-Kept: a",
                    "strict-transport-security: max-age=1",
                    "x-added: yes",
                    "x-replaced: ours",
                ],
                "{status}"
            );
            assert!(stash.is_empty(), "{status} left edits for a second pass");
        }
    }

    /// The write path can run between the routing of a request, which stashes
    /// the edits, and the first byte of its response. Edits run then would
    /// leave alone, ahead of any status line.
    #[test]
    fn response_edits_wait_for_a_whole_head() {
        for received in ["", "HTTP/1.1 200 OK\r\nX-Kept: a\r\n"] {
            let mut stash = vec![edit("x-added", "yes", HeaderEditMode::Append)];
            let headers = edited(received, &mut stash);
            assert!(!headers.iter().any(|header| header.starts_with("x-added")));
            assert_eq!(stash.len(), 1, "{received:?} spent the edits");
        }
    }

    /// Insertion offset arithmetic: when the response already carries
    /// elided headers (kawa marks suppressed headers as `Store::Empty`
    /// instead of removing them), inserting two new headers must keep
    /// them contiguous AND keep the `end_header` flag block trailing.
    #[test]
    fn test_response_edit_offsets_with_elided_headers() {
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf);
        kawa.detached.status_line = StatusLine::Response {
            version: Version::V11,
            code: 200,
            status: Store::Static(b"200"),
            reason: Store::Static(b"OK"),
        };
        // Pre-populate with a real header, an elided header (suppressed
        // by an earlier kawa pass), another real header, and finally the
        // end-of-headers flag block.
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"server"),
            val: Store::Static(b"sozu"),
        }));
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Empty,
            val: Store::Empty,
        }));
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"content-length"),
            val: Store::Static(b"3"),
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));

        apply_response_header_edits(
            &mut kawa,
            &[
                HeaderEdit {
                    key: b"x-frame-options".to_vec(),
                    val: b"DENY".to_vec(),
                    mode: HeaderEditMode::Append,
                },
                HeaderEdit {
                    key: b"x-content-type-options".to_vec(),
                    val: b"nosniff".to_vec(),
                    mode: HeaderEditMode::Append,
                },
            ],
        );

        let names: Vec<Vec<u8>> = pretty_blocks(&kawa).into_iter().map(|(k, _)| k).collect();
        assert_eq!(
            names,
            vec![
                b"server".to_vec(),
                b"<elided>".to_vec(),
                b"content-length".to_vec(),
                b"x-frame-options".to_vec(),
                b"x-content-type-options".to_vec(),
            ],
            "new headers must land in order, between the last real header and the end-of-headers flag"
        );

        // The end-of-headers flag must still be the final block.
        assert!(
            matches!(
                kawa.blocks.back(),
                Some(Block::Flags(Flags {
                    end_header: true,
                    ..
                }))
            ),
            "end_header flag must remain the last block"
        );
    }

    /// Delete-by-name with elided headers around the target: the elided
    /// blocks must survive the retain pass (their `key.data()` would
    /// panic) and the targeted header must be dropped.
    #[test]
    fn test_response_edit_delete_skips_elided_blocks() {
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf);
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Empty,
            val: Store::Empty,
        }));
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"x-internal"),
            val: Store::Static(b"secret"),
        }));
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Empty,
            val: Store::Empty,
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));

        apply_response_header_edits(
            &mut kawa,
            &[HeaderEdit {
                key: b"X-Internal".to_vec(),
                val: Vec::new(),
                mode: HeaderEditMode::Append,
            }],
        );

        let names: Vec<Vec<u8>> = pretty_blocks(&kawa).into_iter().map(|(k, _)| k).collect();
        assert_eq!(
            names,
            vec![b"<elided>".to_vec(), b"<elided>".to_vec()],
            "x-internal must be dropped; elided blocks must survive the retain pass"
        );
    }

    /// Delete-then-set: the helper applies all deletes first, then
    /// inserts the non-empty edits. Two edits with the same key
    /// (one delete, one set) effectively replace the value.
    #[test]
    fn test_response_edit_delete_then_set_replaces() {
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf);
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"cache-control"),
            val: Store::Static(b"public"),
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));

        apply_response_header_edits(
            &mut kawa,
            &[
                HeaderEdit {
                    key: b"Cache-Control".to_vec(),
                    val: Vec::new(),
                    mode: HeaderEditMode::Append,
                },
                HeaderEdit {
                    key: b"Cache-Control".to_vec(),
                    val: b"no-store".to_vec(),
                    mode: HeaderEditMode::Append,
                },
            ],
        );

        let pairs = pretty_blocks(&kawa);
        assert_eq!(pairs.len(), 1, "only the replacement header must remain");
        assert_eq!(pairs[0].0, b"Cache-Control");
        assert_eq!(pairs[0].1, b"no-store");
    }

    /// `SetIfAbsent` MUST NOT add a second header when the upstream
    /// response already carries one with the same name. This is the
    /// HSTS-on-listener-default contract: if the backend already
    /// emitted its own `Strict-Transport-Security`, the operator's
    /// listener-default policy steps aside (RFC 6797 §6.1).
    #[test]
    fn test_response_edit_set_if_absent_skips_when_present() {
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf);
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"strict-transport-security"),
            val: Store::Static(b"max-age=12345"),
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));

        apply_response_header_edits(
            &mut kawa,
            &[HeaderEdit {
                key: b"strict-transport-security".to_vec(),
                val: b"max-age=31536000".to_vec(),
                mode: HeaderEditMode::SetIfAbsent,
            }],
        );

        let pairs = pretty_blocks(&kawa);
        assert_eq!(
            pairs.len(),
            1,
            "SetIfAbsent must not duplicate an existing header"
        );
        assert_eq!(pairs[0].0, b"strict-transport-security");
        assert_eq!(
            pairs[0].1, b"max-age=12345",
            "the upstream-supplied STS value must be preserved unchanged"
        );
    }

    /// `SetIfAbsent` MUST insert the new header when no upstream
    /// header with the same name is present. The new entry lands
    /// before the end-of-headers flag (same insertion point as a
    /// regular `Append`).
    #[test]
    fn test_response_edit_set_if_absent_inserts_when_absent() {
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf);
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"server"),
            val: Store::Static(b"sozu"),
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));

        apply_response_header_edits(
            &mut kawa,
            &[HeaderEdit {
                key: b"strict-transport-security".to_vec(),
                val: b"max-age=31536000".to_vec(),
                mode: HeaderEditMode::SetIfAbsent,
            }],
        );

        let pairs = pretty_blocks(&kawa);
        assert_eq!(
            pairs.len(),
            2,
            "SetIfAbsent must insert exactly one new header when absent"
        );
        assert_eq!(pairs[0].0, b"server");
        assert_eq!(pairs[1].0, b"strict-transport-security");
        assert_eq!(pairs[1].1, b"max-age=31536000");

        // The end-of-headers flag must remain the final block.
        assert!(
            matches!(
                kawa.blocks.back(),
                Some(Block::Flags(Flags {
                    end_header: true,
                    ..
                }))
            ),
            "end_header flag must remain the last block"
        );
    }

    #[test]
    fn test_response_edit_set_replaces_existing_header() {
        // `HeaderEditMode::Set` is delete-then-insert: a pre-existing
        // header with the matching name (case-insensitive) must be
        // dropped, and the new value inserted exactly once.
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf);
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"Strict-Transport-Security"),
            val: Store::Static(b"max-age=300"),
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));

        apply_response_header_edits(
            &mut kawa,
            &[HeaderEdit {
                key: b"strict-transport-security".to_vec(),
                val: b"max-age=31536000; includeSubDomains".to_vec(),
                mode: HeaderEditMode::Set,
            }],
        );

        let pairs = pretty_blocks(&kawa);
        assert_eq!(
            pairs.len(),
            1,
            "Set must drop the pre-existing header and insert exactly one"
        );
        assert_eq!(pairs[0].0, b"strict-transport-security");
        assert_eq!(pairs[0].1, b"max-age=31536000; includeSubDomains");
    }

    #[test]
    fn test_response_edit_set_inserts_when_absent() {
        // `Set` with no pre-existing header must still insert the new
        // value (the retain pass is a no-op when nothing matches).
        let mut buf = vec![0u8; 4096];
        let mut kawa = make_kawa(&mut buf);
        kawa.blocks.push_back(Block::Header(Pair {
            key: Store::Static(b"server"),
            val: Store::Static(b"sozu"),
        }));
        kawa.blocks.push_back(Block::Flags(Flags {
            end_body: false,
            end_chunk: false,
            end_header: true,
            end_stream: false,
        }));

        apply_response_header_edits(
            &mut kawa,
            &[HeaderEdit {
                key: b"strict-transport-security".to_vec(),
                val: b"max-age=31536000".to_vec(),
                mode: HeaderEditMode::Set,
            }],
        );

        let pairs = pretty_blocks(&kawa);
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].0, b"server");
        assert_eq!(pairs[1].0, b"strict-transport-security");
        assert_eq!(pairs[1].1, b"max-age=31536000");
    }
}
