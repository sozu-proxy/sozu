//! What the status of a response says of its shape: which ones are interim, and
//! which ones have no content.
//!
//! A backend may send any number of interim (1xx) heads before the final one
//! (RFC 9110 §15.2). Each parses as a message of its own, that ends with its
//! head, so [`crate::Kawa::is_terminated`] does not say that a response is over:
//! [`holds_whole_response`] does.

use crate::{AsBuffer, Block, Flags, Kawa, OutBlock, ParsingPhase, StatusLine, Store, Version};

/// Whether a response of status `code` has no content by definition: a 1xx, a
/// 204 or a 304 (RFC 9110 §6.4.1).
///
/// A response to HEAD has none either, and its status does not tell.
pub fn status_has_no_content(code: u16) -> bool {
    matches!(code, 100..=199 | 204 | 304)
}

/// Whether `kawa` holds the head of an interim (1xx) response.
///
/// Such a head ends as a message of its own, so [`Kawa::is_terminated`]
/// holds for it while the response it announces is still to come (RFC 9110
/// §15.2). Whoever asks whether a response is over must ask this too. A 101
/// is final: the connection switches protocol behind it.
pub fn holds_interim_head<T: AsBuffer>(kawa: &Kawa<T>) -> bool {
    matches!(
        kawa.detached.status_line,
        StatusLine::Response {
            code: 100 | 102..=199,
            ..
        }
    )
}

/// Whether `kawa` holds a response the backend sent whole: terminated, and
/// not an interim head the response is still to follow
/// ([`holds_interim_head`]).
pub fn holds_whole_response<T: AsBuffer>(kawa: &Kawa<T>) -> bool {
    kawa.is_terminated() && !holds_interim_head(kawa)
}

/// Whether `kawa` holds the whole head of a `101 Switching Protocols`.
///
/// The response is over there ([`holds_whole_response`]), and the exchange is not:
/// what comes behind that head is the protocol the two peers agreed on, for who
/// relays it once the client has the head. Until then the backend owes nothing:
/// its close, or a timeout, must not discard what it sent.
pub fn holds_protocol_switch<T: AsBuffer>(kawa: &Kawa<T>) -> bool {
    kawa.is_terminated()
        && matches!(
            kawa.detached.status_line,
            StatusLine::Response { code: 101, .. }
        )
}

/// Whether the final head of the response `kawa` is for is still to come:
/// nothing decoded yet, or an interim head only.
pub fn awaits_final_head<T: AsBuffer>(kawa: &Kawa<T>) -> bool {
    kawa.is_initial() || holds_interim_head(kawa)
}

/// Whether an HTTP/1 backend sent more behind an interim head the client has
/// not taken yet.
///
/// [`crate::h1::parse`] reads nothing past that head, so the bytes, which may be
/// the whole response, wait in the storage for the head to leave and `kawa` to
/// be cleared. Until then the backend owes nothing: its close, or its timeout,
/// must not discard them. Bytes left in the middle of the head itself are not
/// behind it: the backend owes their end.
pub fn holds_bytes_behind_interim_head<T: AsBuffer>(kawa: &Kawa<T>) -> bool {
    kawa.is_terminated() && holds_interim_head(kawa) && !kawa.storage.unparsed_data().is_empty()
}

/// Make room in `kawa` for the response that follows an interim head the
/// client has not taken yet, and answer whether there was one.
///
/// For an HTTP/2 backend only. Its connection carries other streams and is
/// read on while the client stalls, so the final HEADERS can arrive first, and
/// must be decoded for the HPACK table of the connection to stay right. What an
/// HTTP/1 backend sends there waits in the storage
/// ([`holds_bytes_behind_interim_head`]).
///
/// An interim head already encoded for the client stays queued, and the
/// response is encoded behind it. The bytes of that head leave the storage for
/// an allocation of their own: the response may need all of the storage, and
/// nobody can ask the backend to send it later. One that is not encoded is
/// dropped: `kawa` holds a single status line, and a client about to receive
/// the response needs no interim one (RFC 9110 §15.2). When what follows is not
/// the response but another interim head, a dropped `100 Continue` comes back in
/// its place ([`requeue_continue`]). The two can be there together, when a
/// second interim head came behind the first. Both converters encode a head
/// whole, so `blocks` never holds the rest of a head `out` starts.
///
/// Once more than the size of the storage is queued apart from it, the next heads
/// stay there, and what follows has only the rest of it: a backend that keeps
/// sending them to an HTTP/1.1 client that stalls does not fill the memory. What an
/// HTTP/2 client has yet to take is never in the storage.
pub fn reopen_behind_interim_head<T: AsBuffer>(kawa: &mut Kawa<T>) -> bool {
    if !kawa.is_terminated() || !holds_interim_head(kawa) {
        return false;
    }
    debug_assert!(
        kawa.blocks.is_empty() || matches!(kawa.blocks[0], Block::StatusLine),
        "an interim head is dropped whole"
    );
    // [`Kawa::clear`], but for what is queued and for `consumed`, which says
    // whether the client has part of it.
    let mut out = std::mem::take(&mut kawa.out);
    let consumed = kawa.consumed;
    kawa.clear();
    let apart = out.iter().map(|block| match block {
        OutBlock::Store(Store::Slice(_) | Store::Detached(_) | Store::Static(_)) => 0,
        OutBlock::Store(store) => store.len(),
        OutBlock::Delimiter => 0,
    });
    if apart.sum::<usize>() <= kawa.storage.capacity() {
        let buffer = kawa.storage.buffer();
        for block in &mut out {
            if let OutBlock::Store(store) = block {
                *store = std::mem::replace(store, Store::Empty).capture(buffer);
            }
        }
        // Nothing points into it any more.
        kawa.storage.clear();
    }
    kawa.out = out;
    kawa.consumed = consumed;
    debug_assert!(
        kawa.is_initial() && kawa.blocks.is_empty(),
        "a reopened response waits for its status line with no block queued"
    );
    true
}

/// Whether `kawa` holds a `100 Continue` the client has nothing of yet, not
/// even encoded.
///
/// It is the one interim head a client may wait for, before it sends the body
/// its backend waits for in turn (RFC 9110 §10.1.1), so no other interim head
/// may take its place: see [`requeue_continue`].
pub fn holds_unencoded_continue<T: AsBuffer>(kawa: &Kawa<T>) -> bool {
    kawa.is_terminated()
        && !kawa.blocks.is_empty()
        && matches!(
            kawa.detached.status_line,
            StatusLine::Response { code: 100, .. }
        )
}

/// Put a `100 Continue` back in place of the interim head `kawa` holds, which
/// took the place of one ([`holds_unencoded_continue`]).
///
/// A 100 says nothing but its status, so nothing had to be kept of the first.
pub fn requeue_continue<T: AsBuffer>(kawa: &mut Kawa<T>) {
    let reopened = reopen_behind_interim_head(kawa);
    debug_assert!(reopened, "a 100 takes the place of an interim head only");
    kawa.detached.status_line = StatusLine::Response {
        version: Version::V20,
        code: 100,
        status: Store::Static(b"100"),
        reason: Store::Static(b"Continue"),
    };
    kawa.push_block(Block::StatusLine);
    kawa.push_block(Block::Flags(Flags {
        end_body: false,
        end_chunk: false,
        end_header: true,
        end_stream: false,
    }));
    kawa.parsing_phase = ParsingPhase::Terminated;
    debug_assert!(
        holds_unencoded_continue(kawa),
        "the client is still to get its 100"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{h1, Buffer, Kind, Pair, SliceBuffer};

    fn make_kawa(buf: &mut [u8]) -> Kawa<SliceBuffer<'_>> {
        Kawa::new(Kind::Response, Buffer::new(SliceBuffer(buf)))
    }

    /// Parse `head` behind what `kawa` already holds.
    fn parse_into<T: AsBuffer>(kawa: &mut Kawa<T>, head: &str) {
        kawa.storage.space()[..head.len()].copy_from_slice(head.as_bytes());
        kawa.storage.fill(head.len());
        h1::parse(kawa, &mut h1::NoCallbacks);
    }

    /// What `kawa` has queued for the client, as the socket would take it.
    fn queued<T: AsBuffer>(kawa: &mut Kawa<T>) -> String {
        kawa.prepare(&mut h1::BlockConverter);
        let bytes = kawa
            .as_io_slice()
            .iter()
            .flat_map(|slice| slice.to_vec())
            .collect::<Vec<_>>();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    const EARLY_HINTS: &str = "HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\n";
    const NO_CONTENT: &str = "HTTP/1.1 204 No Content\r\nX-Final: 1\r\n\r\n";

    #[test]
    fn a_status_without_content_is_a_1xx_a_204_or_a_304() {
        let without: Vec<u16> = (0..1000)
            .filter(|code| status_has_no_content(*code))
            .collect();
        let mut expected: Vec<u16> = (100..200).collect();
        expected.extend([204, 304]);
        assert_eq!(without, expected);
    }

    /// An interim head ends as a message of its own, but only a final one is
    /// the response. A 101 is final.
    #[test]
    fn an_interim_head_is_not_a_whole_response() {
        for (status, interim) in [
            (100, true),
            (101, false),
            (102, true),
            (103, true),
            (199, true),
            (200, false),
            (204, false),
        ] {
            let mut buf = [0; 128];
            let mut kawa = make_kawa(&mut buf);
            assert!(!holds_interim_head(&kawa) && !holds_whole_response(&kawa));
            parse_into(
                &mut kawa,
                &format!("HTTP/1.1 {status} Any\r\nContent-Length: 0\r\n\r\n"),
            );
            assert!(kawa.is_terminated(), "{status}");
            assert_eq!(holds_interim_head(&kawa), interim, "{status}");
            assert_eq!(holds_whole_response(&kawa), !interim, "{status}");
        }
    }

    /// The response follows an interim head already encoded for the client,
    /// whether or not the client has taken part of it, and replaces one that
    /// is not, a second one behind the first included. Nothing else makes
    /// room for another head.
    #[test]
    fn a_response_goes_behind_an_encoded_interim_head_and_replaces_any_other() {
        for (encoded, taken, again) in [
            (false, 0, false),
            (true, 0, false),
            (true, 9, false),
            (false, 0, true),
            (true, 0, true),
            (true, 9, true),
            (true, EARLY_HINTS.len(), true),
        ] {
            let mut buf = [0; 256];
            let mut kawa = make_kawa(&mut buf);
            parse_into(&mut kawa, EARLY_HINTS);
            if encoded {
                assert_eq!(queued(&mut kawa), EARLY_HINTS);
                kawa.consume(taken);
            }
            assert!(reopen_behind_interim_head(&mut kawa));
            assert!(kawa.is_initial());
            assert_eq!(kawa.consumed, taken > 0, "the client's part is not lost");
            if again {
                parse_into(&mut kawa, "HTTP/1.1 102 Processing\r\nX-A: b\r\n\r\n");
                assert!(reopen_behind_interim_head(&mut kawa), "a second one");
                assert!(kawa.is_initial() && kawa.blocks.is_empty());
                assert_eq!(kawa.consumed, taken > 0);
            }
            parse_into(&mut kawa, NO_CONTENT);
            assert!(holds_whole_response(&kawa));
            assert!(
                !reopen_behind_interim_head(&mut kawa),
                "a second response never follows the first"
            );
            let expected = if encoded {
                format!("{}{NO_CONTENT}", &EARLY_HINTS[taken..])
            } else {
                NO_CONTENT.to_owned()
            };
            assert_eq!(
                queued(&mut kawa),
                expected,
                "encoded={encoded} taken={taken} again={again}"
            );
        }
        let mut buf = [0; 128];
        let mut kawa = make_kawa(&mut buf);
        assert!(!reopen_behind_interim_head(&mut kawa), "no head at all");
        parse_into(&mut kawa, "HTTP/1.1 103 Early Hints\r\nLink: ");
        assert!(!reopen_behind_interim_head(&mut kawa), "a head in parts");
    }

    /// An interim head that is dropped gives its room back, even behind one that
    /// the client took: a backend may send many of them to a client that stalls,
    /// and the response still has to fit.
    ///
    /// TO SEE THIS RED: empty the storage only if nothing was consumed either;
    /// 40 octets of the 128 are left behind the first head.
    #[test]
    fn the_room_of_a_dropped_interim_head_is_free_again() {
        for taken in [false, true] {
            let mut buf = [0; 128];
            let mut kawa = make_kawa(&mut buf);
            parse_into(&mut kawa, EARLY_HINTS);
            if taken {
                assert_eq!(queued(&mut kawa), EARLY_HINTS);
                assert!(reopen_behind_interim_head(&mut kawa));
                parse_into(&mut kawa, EARLY_HINTS);
                kawa.consume(EARLY_HINTS.len());
            }
            assert_eq!(kawa.consumed, taken);
            for _ in 0..8 {
                assert!(kawa.out.is_empty() && !kawa.blocks.is_empty());
                assert!(reopen_behind_interim_head(&mut kawa));
                assert_eq!(kawa.storage.available_space(), 128, "taken={taken}");
                parse_into(&mut kawa, EARLY_HINTS);
            }
            assert_eq!(queued(&mut kawa), EARLY_HINTS);
        }
    }

    /// A response has the whole storage, whatever the client has yet to take of the
    /// interim head before it. That one can be longer than the storage, in its HTTP/1.1
    /// form and with the fields that a proxy adds.
    ///
    /// TO SEE THIS RED: in `reopen_behind_interim_head`, empty the storage only when
    /// nothing is queued; the response has no room behind the 103. Or count the
    /// `Store::Slice` and the `Store::Static` as well.
    #[test]
    fn a_response_has_the_whole_storage_behind_a_queued_interim_head() {
        let link = "h".repeat(128);
        let hints = format!("HTTP/1.1 103 FromH2\r\nLink: {link}\r\nX-Id: 1\r\n\r\n");
        let response = format!("HTTP/1.1 204 Any\r\nX-Final: {}\r\n\r\n", "f".repeat(90));
        for taken in [0, 1, 40, hints.len() - 1, hints.len()] {
            let mut buf = [b'h'; 128];
            let mut kawa = make_kawa(&mut buf);
            kawa.storage.fill(128);
            let link = Store::new_slice(kawa.storage.buffer(), kawa.storage.data());
            kawa.detached.status_line = StatusLine::Response {
                version: Version::V11,
                code: 103,
                status: Store::Static(b"103"),
                reason: Store::Static(b"FromH2"),
            };
            kawa.push_block(Block::StatusLine);
            for (key, val) in [("Link", link), ("X-Id", Store::from_slice(b"1"))] {
                let key = Store::Static(key.as_bytes());
                kawa.push_block(Block::Header(Pair { key, val }));
            }
            kawa.push_block(Block::Flags(Flags {
                end_body: false,
                end_chunk: false,
                end_header: true,
                end_stream: false,
            }));
            kawa.parsing_phase = ParsingPhase::Terminated;
            assert_eq!(queued(&mut kawa), hints);
            kawa.consume(taken);
            assert!(reopen_behind_interim_head(&mut kawa));
            assert_eq!(kawa.storage.available_space(), 128, "taken={taken}");
            parse_into(&mut kawa, &response);
            assert!(holds_whole_response(&kawa), "taken={taken}");
            let expected = format!("{}{response}", &hints[taken..]);
            assert_eq!(queued(&mut kawa), expected, "taken={taken}");
            kawa.consume(expected.len());
            assert!(kawa.is_completed(), "taken={taken}");
        }
    }

    /// Interim heads do not pile up in memory when a client stalls: once they take more
    /// than the size of the storage, the next ones have to fit behind the last.
    ///
    /// TO SEE THIS RED: in `reopen_behind_interim_head`, drop the comparison with the
    /// capacity of the storage; the storage is always empty.
    #[test]
    fn queued_interim_heads_never_fill_the_memory() {
        let mut buf = [0; 128];
        let mut kawa = make_kawa(&mut buf);
        for heads in 1..=7 {
            parse_into(&mut kawa, EARLY_HINTS);
            assert_eq!(queued(&mut kawa).len(), heads * EARLY_HINTS.len());
            assert!(reopen_behind_interim_head(&mut kawa));
            // Each has 26 octets that are not constants, so five of them pass 128.
            let room = 128 - EARLY_HINTS.len() * heads.saturating_sub(5);
            assert_eq!(kawa.storage.available_space(), room, "{heads}");
        }
    }

    /// The 100 that is put back ends its own head and nothing else: over HTTP/2,
    /// the response comes behind it on the same stream.
    #[test]
    fn a_requeued_continue_leaves_its_stream_open() {
        let mut buf = [0; 256];
        let mut kawa = make_kawa(&mut buf);
        parse_into(&mut kawa, EARLY_HINTS);
        requeue_continue(&mut kawa);
        assert!(matches!(
            kawa.blocks.make_contiguous(),
            [
                Block::StatusLine,
                Block::Flags(Flags {
                    end_body: false,
                    end_chunk: false,
                    end_header: true,
                    end_stream: false,
                })
            ]
        ));
    }

    /// A client may wait for a 100 before it sends its body, and for no other
    /// interim head: one that is not encoded yet takes the place of the head
    /// that dropped it, behind what is already on its way.
    #[test]
    fn a_continue_outlives_the_interim_heads_behind_it() {
        const CONTINUE: &str = "HTTP/1.1 100 Continue\r\n\r\n";
        for encoded in [false, true] {
            let mut buf = [0; 256];
            let mut kawa = make_kawa(&mut buf);
            if encoded {
                parse_into(&mut kawa, EARLY_HINTS);
                assert!(!holds_unencoded_continue(&kawa), "a 103 can be dropped");
                assert_eq!(queued(&mut kawa), EARLY_HINTS);
                assert!(reopen_behind_interim_head(&mut kawa));
            }
            parse_into(&mut kawa, CONTINUE);
            assert!(holds_unencoded_continue(&kawa));
            for _ in 0..2 {
                assert!(reopen_behind_interim_head(&mut kawa));
                assert!(!holds_unencoded_continue(&kawa));
                parse_into(&mut kawa, EARLY_HINTS);
                requeue_continue(&mut kawa);
                assert!(holds_unencoded_continue(&kawa) && holds_interim_head(&kawa));
            }
            let on_its_way = if encoded { EARLY_HINTS } else { "" };
            assert_eq!(queued(&mut kawa), format!("{on_its_way}{CONTINUE}"));
            assert!(!holds_unencoded_continue(&kawa), "it is on its way too");
        }
        let mut buf = [0; 256];
        let mut kawa = make_kawa(&mut buf);
        parse_into(&mut kawa, NO_CONTENT);
        assert!(!holds_unencoded_continue(&kawa));
    }

    /// What an H1 backend sends behind an interim head waits in the buffer:
    /// it is not parsed, and it is what keeps the backend from being closed
    /// or timed out.
    #[test]
    fn bytes_behind_an_interim_head_are_held_until_it_leaves() {
        let mut buf = [0; 256];
        let mut kawa = make_kawa(&mut buf);
        assert!(awaits_final_head(&kawa));
        parse_into(&mut kawa, EARLY_HINTS);
        assert!(awaits_final_head(&kawa) && !holds_bytes_behind_interim_head(&kawa));
        parse_into(&mut kawa, NO_CONTENT);
        assert!(holds_interim_head(&kawa) && holds_bytes_behind_interim_head(&kawa));

        assert_eq!(queued(&mut kawa), EARLY_HINTS);
        kawa.consume(EARLY_HINTS.len());
        kawa.clear();
        parse_into(&mut kawa, "");
        assert!(holds_whole_response(&kawa) && !awaits_final_head(&kawa));
        assert!(!holds_bytes_behind_interim_head(&kawa));
        assert_eq!(queued(&mut kawa), NO_CONTENT);

        // A head received in part keeps no backend: the client waits for it.
        let mut buf = [0; 256];
        let mut kawa = make_kawa(&mut buf);
        parse_into(&mut kawa, "HTTP/1.1 103 Early Hints\r\nLink: </a");
        assert!(holds_interim_head(&kawa) && !kawa.storage.unparsed_data().is_empty());
        assert!(!holds_bytes_behind_interim_head(&kawa));
    }

    /// What comes behind a 101 is not HTTP: it waits as it came, for who relays it.
    #[test]
    fn a_whole_101_switches_the_protocol_of_what_follows() {
        let mut buf = [0; 256];
        let mut kawa = make_kawa(&mut buf);
        assert!(!holds_protocol_switch(&kawa));
        parse_into(&mut kawa, "HTTP/1.1 101 Any\r\nUpgrade: echo\r\n");
        assert!(!holds_protocol_switch(&kawa), "a head received in part");
        parse_into(&mut kawa, "\r\nHTTP/1.1 is not spoken here");
        assert!(holds_protocol_switch(&kawa) && holds_whole_response(&kawa));
        assert_eq!(kawa.storage.unparsed_data(), b"HTTP/1.1 is not spoken here");

        for other in [EARLY_HINTS, NO_CONTENT] {
            let mut buf = [0; 256];
            let mut kawa = make_kawa(&mut buf);
            parse_into(&mut kawa, other);
            assert!(kawa.is_terminated() && !holds_protocol_switch(&kawa));
        }
    }
}
