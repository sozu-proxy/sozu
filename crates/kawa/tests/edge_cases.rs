use std::{io::Write, str::from_utf8};

use kawa::{
    h1, AsBuffer, Block, BodySize, Buffer, Flags, Kawa, Kind, OutBlock, ParsingErrorKind,
    ParsingPhase, ParsingPhaseMarker, SliceBuffer, StatusLine, Store,
};

#[test]
fn compressed_chunked() {
    const REQUEST: &[u8] = b"\
GET /image.jpg HTTP/1.1\r\n\
Host: www.compressed.com\r\n\
Transfer-Encoding: gzip,chunked\r\n\r\n0\r\n\r\n";

    let mut buffer = vec![0; 4096];
    let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
    req.storage.write_all(REQUEST).expect("write");
    h1::parse(&mut req, &mut h1::NoCallbacks);
    kawa::debug_kawa(&req);
    assert!(req.is_streaming());
    assert!(req.is_terminated());
    assert!(req.storage.unparsed_data().is_empty());
}

#[test]
fn multiple_content_length() {
    const REQUEST_VALID: &[u8] = b"\
GET /image.jpg HTTP/1.1\r\n\
Host: www.compressed.com\r\n\
Content-Length: 3\r\n\
Content-Length: 3\r\n\r\nABC";
    const REQUEST_INVALID: &[u8] = b"\
GET /image.jpg HTTP/1.1\r\n\
Host: www.compressed.com\r\n\
Content-Length: 3\r\n\
Content-Length: 4\r\n\r\nABCD";

    let mut buffer = vec![0; 4096];
    let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
    req.storage.write_all(REQUEST_VALID).expect("write");
    h1::parse(&mut req, &mut h1::NoCallbacks);
    kawa::debug_kawa(&req);
    assert!(req.body_size == BodySize::Length(3));
    assert!(req.is_terminated());
    assert!(req.storage.unparsed_data().is_empty());

    req.clear();
    req.storage.write_all(REQUEST_INVALID).expect("write");
    h1::parse(&mut req, &mut h1::NoCallbacks);
    kawa::debug_kawa(&req);
    assert!(req.is_error());
}

#[test]
fn content_length_must_be_digits_only() {
    // RFC 9110 §8.6: Content-Length = 1*DIGIT. `usize::from_str` also accepts
    // one leading '+', so `+5` used to frame a 5-byte body on a value a peer
    // may refuse or read differently, and was forwarded verbatim (CWE-444).
    // The same header processing serves requests and responses.
    const REFUSED: &[&[u8]] = &[
        b"+5",
        b"+0",
        b"-0",
        b"+",
        b"",
        b"0x5",
        b"5 5",
        // a list, even of identical values, stays refused as before
        b"5, 5",
        b"5.0",
        // ARABIC-INDIC DIGIT FIVE
        "\u{665}".as_bytes(),
        // one past u64::MAX
        b"18446744073709551616",
    ];
    const ACCEPTED: &[(&[u8], usize)] = &[(b"005", 5), (b"0", 0), (b"5", 5)];

    let mut buffer = vec![0; 4096];
    for kind in [Kind::Request, Kind::Response] {
        let head: &[u8] = match kind {
            Kind::Request => b"POST / HTTP/1.1\r\nHost: a\r\n",
            Kind::Response => b"HTTP/1.1 200 OK\r\n",
        };
        for value in REFUSED {
            let mut msg = head.to_vec();
            msg.extend_from_slice(b"Content-Length: ");
            msg.extend_from_slice(value);
            msg.extend_from_slice(b"\r\n\r\nHello");
            let mut kawa = Kawa::new(kind, Buffer::new(SliceBuffer(&mut buffer[..])));
            kawa.storage.write_all(&msg).expect("write");
            h1::parse(&mut kawa, &mut h1::NoCallbacks);
            assert!(
                kawa.is_error(),
                "{kind:?} Content-Length {:?}: body_size={:?} phase={:?}",
                String::from_utf8_lossy(value),
                kawa.body_size,
                kawa.parsing_phase
            );
        }
        for (value, length) in ACCEPTED {
            let mut msg = head.to_vec();
            msg.extend_from_slice(b"Content-Length: ");
            msg.extend_from_slice(value);
            msg.extend_from_slice(b"\r\n\r\n");
            msg.extend_from_slice(&b"Hello"[..*length]);
            let mut kawa = Kawa::new(kind, Buffer::new(SliceBuffer(&mut buffer[..])));
            kawa.storage.write_all(&msg).expect("write");
            h1::parse(&mut kawa, &mut h1::NoCallbacks);
            assert!(
                !kawa.is_error(),
                "{kind:?} Content-Length {:?}: phase={:?}",
                String::from_utf8_lossy(value),
                kawa.parsing_phase
            );
            assert_eq!(kawa.body_size, BodySize::Length(*length));
            assert!(kawa.is_terminated());
            assert!(kawa.storage.unparsed_data().is_empty());
        }
    }
}

#[test]
fn multiple_length_information() {
    const REQUEST: &[u8] = b"\
GET /image.jpg HTTP/1.1\r\n\
Host: www.compressed.com\r\n\
Content-Length: 3\r\n\
Content-Length: 3\r\n\
Transfer-Encoding: chunked\r\n\
Transfer-Encoding: chunked\r\n\
Content-Length: 4\r\n\r\n0\r\n\r\n";

    let mut buffer = vec![0; 4096];
    let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
    req.storage.write_all(REQUEST).expect("write");
    h1::parse(&mut req, &mut h1::NoCallbacks);
    kawa::debug_kawa(&req);
    assert!(req.is_terminated());
    assert!(req.is_streaming());
    assert!(req.storage.unparsed_data().is_empty());
    for block in &req.blocks {
        if let Block::Header(header) = block {
            if let Some(key) = header.key.data_opt(&buffer) {
                assert_ne!(key, b"Content-Length");
            }
        }
    }
}

#[test]
fn transfer_encoding_ows_and_final_coding() {
    // RFC 9112 §6.1 / RFC 9110 §5.6.3: chunked framing is selected only
    // when "chunked" is the FINAL transfer-coding, after trimming OWS
    // (SP/HTAB) from the header value and from each comma-separated
    // token. This is a regression test for sozu-proxy/sozu#726: the
    // pre-fix code did a suffix-only, untrimmed compare, so a value like
    // "chunked\t" (trailing tab) neither matched nor was rejected, and
    // Content-Length framing silently stayed active while the malformed
    // Transfer-Encoding header was left un-elided -- both framing headers
    // reached the backend.
    let mut buffer = vec![0; 4096];

    // 1. plain chunked
    {
        const REQUEST: &[u8] = b"\
GET / HTTP/1.1\r\n\
Host: example.com\r\n\
Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(REQUEST).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert_eq!(req.body_size, BodySize::Chunked);
        assert!(!req.is_error());
    }

    // 2. trailing tab -- the #726 regression case
    {
        const REQUEST: &[u8] = b"\
GET / HTTP/1.1\r\n\
Host: example.com\r\n\
Transfer-Encoding: chunked\t\r\n\r\n0\r\n\r\n";
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(REQUEST).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert_eq!(req.body_size, BodySize::Chunked);
        assert!(!req.is_error());
    }

    // 3. surrounding OWS
    {
        const REQUEST: &[u8] = b"\
GET / HTTP/1.1\r\n\
Host: example.com\r\n\
Transfer-Encoding:  chunked \r\n\r\n0\r\n\r\n";
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(REQUEST).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert_eq!(req.body_size, BodySize::Chunked);
        assert!(!req.is_error());
    }

    // 4. "gzip, chunked" -- chunked is the final coding
    {
        const REQUEST: &[u8] = b"\
GET / HTTP/1.1\r\n\
Host: example.com\r\n\
Transfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n";
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(REQUEST).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert_eq!(req.body_size, BodySize::Chunked);
        assert!(!req.is_error());
    }

    // 5. "chunked, gzip" -- chunked is NOT the final coding -> reject
    {
        const REQUEST: &[u8] = b"\
GET / HTTP/1.1\r\n\
Host: example.com\r\n\
Transfer-Encoding: chunked, gzip\r\n\r\nabc";
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(REQUEST).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert!(req.is_error());
    }

    // 6. "identity" -- not chunked at all -> reject
    {
        const REQUEST: &[u8] = b"\
GET / HTTP/1.1\r\n\
Host: example.com\r\n\
Transfer-Encoding: identity\r\n\r\n";
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(REQUEST).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert!(req.is_error());
    }

    // 7. "xchunked" -- false positive under the old suffix-only check -> reject
    {
        const REQUEST: &[u8] = b"\
GET / HTTP/1.1\r\n\
Host: example.com\r\n\
Transfer-Encoding: xchunked\r\n\r\n";
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(REQUEST).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert!(req.is_error());
    }
}

/// Returns the value of the first non-elided header matching `name`.
fn header_value<'a>(req: &'a Kawa<SliceBuffer<'a>>, name: &[u8]) -> Option<&'a [u8]> {
    let buf = req.storage.buffer();
    req.blocks.iter().find_map(|block| match block {
        Block::Header(header) => {
            let key = header.key.data_opt(buf)?;
            if key.eq_ignore_ascii_case(name) {
                header.val.data_opt(buf)
            } else {
                None
            }
        }
        _ => None,
    })
}

#[test]
fn header_value_excludes_surrounding_ows() {
    // RFC 9112 §5: "A field value does not include leading or trailing
    // whitespace." Leading OWS was already stripped (the `take_while` after
    // the colon), but `achar` accepts SP/HTAB, so trailing OWS was swallowed
    // into the stored value. Two distinct defects followed, both fixed by
    // trimming the value at parse time:
    //
    //   * `Transfer-Encoding: chunked\t` selects chunked framing (the value
    //     is OWS-trimmed to decide the final coding) yet was FORWARDED
    //     verbatim. A peer that does not itself trim then sees a coding it
    //     does not recognise and -- the Content-Length having been elided
    //     per RFC 9110 §6.3 -- no length either, so it reads the chunked
    //     body as a pipelined message: a TE.TE desync. Deciding framing on a
    //     normalized reading while forwarding the un-normalized bytes is the
    //     gap; forward the coding we actually framed on.
    //
    //   * `Content-Length: 5 ` is a legal field value, but `"5 ".parse()`
    //     returned None and the request was rejected outright.
    let mut buffer = vec![0; 4096];

    // 1. the forwarded Transfer-Encoding is the coding we framed on
    {
        const REQUEST: &[u8] = b"\
GET / HTTP/1.1\r\n\
Host: example.com\r\n\
Transfer-Encoding: chunked\t\r\n\r\n0\r\n\r\n";
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(REQUEST).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert_eq!(req.body_size, BodySize::Chunked);
        assert!(!req.is_error());
        assert_eq!(
            header_value(&req, b"transfer-encoding"),
            Some(&b"chunked"[..]),
            "the Transfer-Encoding we framed on must be forwarded canonically, \
             not as the obfuscated spelling we received"
        );
    }

    // 2. trailing OWS no longer rejects a legal Content-Length
    {
        const REQUEST: &[u8] = b"\
POST / HTTP/1.1\r\n\
Host: example.com\r\n\
Content-Length: 5 \r\n\r\nHello";
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(REQUEST).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert!(!req.is_error());
        assert_eq!(req.body_size, BodySize::Length(5));
    }

    // 3. the rule is general, not Transfer-Encoding specific: leading and
    //    trailing OWS around any field value are not part of the value.
    {
        const REQUEST: &[u8] = b"\
GET / HTTP/1.1\r\n\
Host: example.com\r\n\
X-Custom: \tvalue \t\r\n\r\n";
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(REQUEST).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert!(!req.is_error());
        assert_eq!(header_value(&req, b"x-custom"), Some(&b"value"[..]));
    }

    // 4. an all-OWS field value trims to empty rather than to whitespace
    {
        const REQUEST: &[u8] = b"\
GET / HTTP/1.1\r\n\
Host: example.com\r\n\
X-Empty: \t \r\n\r\n";
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(REQUEST).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert!(!req.is_error());
        assert_eq!(header_value(&req, b"x-empty"), Some(&b""[..]));
    }
}

#[test]
fn transfer_encoding_ows_elides_content_length() {
    // "Transfer-Encoding: chunked\t" (trailing tab) alongside a
    // Content-Length must still select chunked framing AND elide the
    // Content-Length, so only one framing header reaches the backend.
    const REQUEST: &[u8] = b"\
GET / HTTP/1.1\r\n\
Host: example.com\r\n\
Content-Length: 3\r\n\
Transfer-Encoding: chunked\t\r\n\r\n0\r\n\r\n";
    let mut buffer = vec![0; 4096];
    let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
    req.storage.write_all(REQUEST).expect("write");
    h1::parse(&mut req, &mut h1::NoCallbacks);
    assert_eq!(req.body_size, BodySize::Chunked);
    assert!(!req.is_error());
    for block in &req.blocks {
        if let Block::Header(header) = block {
            if let Some(key) = header.key.data_opt(&buffer) {
                assert_ne!(key, b"Content-Length");
            }
        }
    }
}

/// What [`h1::parse`] told its caller, in order.
#[derive(Default)]
struct Told(Vec<&'static str>);

impl<T: AsBuffer> h1::ParserCallbacks<T> for Told {
    fn on_headers(&mut self, _kawa: &mut Kawa<T>) {
        self.0.push("headers");
    }
    fn on_content_length_overridden(&mut self, kawa: &Kawa<T>) {
        let is_length = |name: &[u8]| name.eq_ignore_ascii_case(b"content-length");
        assert!(
            !kawa.header_lines().any(|(name, _)| is_length(name)),
            "the Content-Length is gone"
        );
        self.0.push("overridden");
    }
}

#[test]
fn an_overridden_content_length_is_told_to_the_caller() {
    // RFC 9112 §6.1: a server closes the connection behind the response to a request that carries
    // both Content-Length and Transfer-Encoding. No Content-Length is left in the message, so its
    // caller has to be told, and only then.
    const CASES: &[(&str, &[&str])] = &[
        (
            "Content-Length: 3\r\nTransfer-Encoding: chunked\r\n",
            &["overridden", "headers"],
        ),
        (
            "Transfer-Encoding: chunked\r\nContent-Length: 3\r\n",
            &["overridden", "headers"],
        ),
        // Once for the message, whatever its lengths are.
        (
            "Content-Length: 3\r\nTransfer-Encoding: gzip\r\nCONTENT-LENGTH: x\r\nTransfer-Encoding: chunked\r\n",
            &["overridden", "headers"],
        ),
        ("Transfer-Encoding: chunked\r\n", &["headers"]),
        ("Content-Length: 3\r\nContent-Length: 3\r\n", &["headers"]),
        // A refused head is not told of.
        ("Content-Length: 3\r\nContent-Length: 4\r\n", &[]),
    ];
    let mut buffer = vec![0; 4096];
    for (fields, told) in CASES {
        for (kind, start_line) in [
            (Kind::Request, "POST / HTTP/1.1\r\nHost: a"),
            (Kind::Response, "HTTP/1.1 200 OK"),
        ] {
            let head = format!("{start_line}\r\n{fields}\r\n");
            let mut kawa = Kawa::new(kind, Buffer::new(SliceBuffer(&mut buffer[..])));
            let mut callbacks = Told::default();
            // It comes one byte at a time, then its body does.
            for byte in head.bytes().chain(*b"3\r\nabc\r\n0\r\n\r\n") {
                kawa.storage.write_all(&[byte]).expect("write");
                h1::parse(&mut kawa, &mut callbacks);
            }
            assert_eq!(callbacks.0, *told, "{head:?}");
        }
    }
}

#[test]
fn transfer_encoding_split_header_lines() {
    // RFC 9110 §5.3: repeated Transfer-Encoding field lines are
    // equivalent to a single comma-joined value, in the order the lines
    // appear on the wire. Regression test: rejecting as soon as one
    // Transfer-Encoding header BLOCK doesn't end in chunked (instead of
    // waiting for the combined/last value) broke split Transfer-Encoding
    // whose final line is chunked.
    let mut buffer = vec![0; 4096];

    // "gzip" then "chunked" on separate lines == "gzip, chunked" as a
    // single value -> chunked is the final coding -> valid chunked
    // framing, not an error.
    {
        const REQUEST: &[u8] = b"\
GET / HTTP/1.1\r\n\
Host: example.com\r\n\
Transfer-Encoding: gzip\r\n\
Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(REQUEST).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert_eq!(req.body_size, BodySize::Chunked);
        assert!(!req.is_error());
        assert!(req.is_terminated());
    }

    // "chunked" then "identity" on separate lines == "chunked, identity"
    // as a single value -> chunked is NOT the final coding -> reject
    // (RFC 9112 §6.3), even though the FIRST line alone ends in chunked.
    {
        const REQUEST: &[u8] = b"\
GET / HTTP/1.1\r\n\
Host: example.com\r\n\
Transfer-Encoding: chunked\r\n\
Transfer-Encoding: identity\r\n\r\n";
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(REQUEST).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert!(req.is_error());
    }
}

#[test]
fn transfer_encoding_response_non_chunked_final_is_not_an_error() {
    // RFC 9112 §6.3's "reject a message whose Transfer-Encoding does not
    // end in chunked" is a REQUEST-only rule: the server cannot ask the
    // client to retry with a different framing, so an unreliable request
    // body length must be rejected outright. A RESPONSE with a
    // Transfer-Encoding that does not end in chunked (e.g. a lone
    // "gzip") is spec-valid instead: the body is close-delimited (read
    // until the connection closes) rather than an error.
    let mut buffer = vec![0; 4096];

    {
        const RESPONSE: &[u8] = b"\
HTTP/1.1 200 OK\r\n\
Transfer-Encoding: gzip\r\n\r\n";
        let mut resp = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(&mut buffer[..])));
        resp.storage.write_all(RESPONSE).expect("write");
        h1::parse(&mut resp, &mut h1::NoCallbacks);
        assert!(!resp.is_error());
        // No Content-Length was present, so the pre-fix reference value
        // is BodySize::Empty (close-delimited: read until connection
        // close), not merely "anything other than Chunked".
        assert_eq!(resp.body_size, BodySize::Empty);
    }

    // A response whose Transfer-Encoding DOES end in chunked still gets
    // chunked framing -- the request-only reject rule above must not
    // suppress genuinely valid chunked responses.
    {
        const RESPONSE: &[u8] = b"\
HTTP/1.1 200 OK\r\n\
Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        let mut resp = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(&mut buffer[..])));
        resp.storage.write_all(RESPONSE).expect("write");
        h1::parse(&mut resp, &mut h1::NoCallbacks);
        assert_eq!(resp.body_size, BodySize::Chunked);
        assert!(!resp.is_error());
        assert!(resp.is_terminated());
    }

    // Regression (the finding): a response whose split Transfer-Encoding lines
    // are "chunked" then "identity" combines to "chunked, identity" -- chunked
    // is NOT the final coding, so the body is close-delimited, NOT chunked. The
    // earlier "chunked" line must not latch chunked framing (the prior fix left
    // body_size stuck at Chunked here).
    {
        const RESPONSE: &[u8] = b"\
HTTP/1.1 200 OK\r\n\
Transfer-Encoding: chunked\r\n\
Transfer-Encoding: identity\r\n\r\n";
        let mut resp = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(&mut buffer[..])));
        resp.storage.write_all(RESPONSE).expect("write");
        h1::parse(&mut resp, &mut h1::NoCallbacks);
        assert!(!resp.is_error());
        assert_eq!(resp.body_size, BodySize::Empty);
    }
}

#[test]
fn transfer_encoding_of_a_response_skips_empty_elements() {
    // RFC 9110 §5.6.1: a recipient ignores the empty elements of a list. So
    // the final coding of "chunked," is chunked, and an empty line behind a
    // "chunked" one changes nothing. Such a response was read until the close:
    // the lines of its chunks were taken for its body. A sender writes no
    // empty element, so those behind the final coding are not forwarded.
    for (lines, forwarded, body_size) in [
        ("chunked,", &["chunked"][..], BodySize::Chunked),
        ("chunked ,\t,", &["chunked"], BodySize::Chunked),
        ("gzip, chunked, ,", &["gzip, chunked"], BodySize::Chunked),
        ("chunked|", &["chunked"], BodySize::Chunked),
        ("chunked|, ,|", &["chunked"], BodySize::Chunked),
        ("gzip,||chunked,", &["gzip", "chunked"], BodySize::Chunked),
        // Before the final coding, they are forwarded as they came.
        (",a,,chunked", &[",a,,chunked"], BodySize::Chunked),
        // Another final coding, or none at all, still leaves the body to the
        // close.
        ("chunked, gzip,", &["chunked, gzip"], BodySize::Empty),
        ("chunked|gzip|", &["chunked", "gzip"], BodySize::Empty),
        ("", &[], BodySize::Empty),
        (",", &[], BodySize::Empty),
    ] {
        let field = |value: &&str| format!("Transfer-Encoding: {value}\r\n");
        let sent: String = lines.split('|').map(|value| field(&value)).collect();
        let kept: String = forwarded.iter().map(field).collect();
        let body = "2\r\nok\r\n0\r\n\r\n";

        let response = format!("HTTP/1.1 200 OK\r\nContent-Length: 1\r\n{sent}\r\n{body}");
        let mut buffer = vec![0; 4096];
        let mut res = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(&mut buffer[..])));
        res.storage.write_all(response.as_bytes()).expect("write");
        h1::parse(&mut res, &mut h1::NoCallbacks);
        assert_eq!(res.body_size, body_size, "{lines:?}");
        assert_eq!(
            res.is_terminated(),
            body_size == BodySize::Chunked,
            "{lines:?}"
        );
        res.prepare(&mut h1::BlockConverter);
        let written: Vec<u8> = res
            .as_io_slice()
            .iter()
            .flat_map(|slice| slice.iter().copied())
            .collect();
        let expected = format!("HTTP/1.1 200 OK\r\n{kept}\r\n{body}");
        assert_eq!(from_utf8(&written), Ok(&expected[..]), "{lines:?}");

        // A request is refused unless its last line ends with chunked itself.
        let request = format!("POST / HTTP/1.1\r\nHost: a\r\n{sent}\r\n{body}");
        let phase = phase_after(Kind::Request, request.as_bytes());
        let is_refused = is_error_in(phase, ParsingPhaseMarker::Headers);
        assert_eq!(is_refused, !lines.ends_with("chunked"), "{lines:?}");
    }
}

/// The end-of-headers flags block the parser pushes right after
/// `ParserCallbacks::on_headers`, which converters read to know whether the
/// message ended with its headers.
fn end_of_headers_flags(kawa: &Kawa<SliceBuffer>) -> Flags {
    kawa.blocks
        .iter()
        .find_map(|block| match block {
            Block::Flags(flags) if flags.end_header => Some(flags.clone()),
            _ => None,
        })
        .expect("a parsed message carries its end-of-headers flags")
}

#[test]
fn request_without_length_has_no_body() {
    // RFC 9112 §6.3 rule 7: a request with neither Content-Length nor
    // Transfer-Encoding has a zero-length body, whatever its method or
    // version; read-until-close (rule 8) applies to responses only. A request
    // pipelined behind it must stay unparsed instead of becoming its body
    // (CWE-444).
    const SECOND: &[u8] = b"GET /second HTTP/1.1\r\nHost: b\r\n\r\n";
    const FIRSTS: &[&[u8]] = &[
        b"GET /first HTTP/1.1\r\nHost: a\r\n\r\n",
        b"HEAD /first HTTP/1.1\r\nHost: a\r\n\r\n",
        b"DELETE /first HTTP/1.1\r\nHost: a\r\n\r\n",
        b"POST /first HTTP/1.1\r\nHost: a\r\n\r\n",
        b"POST /first HTTP/1.0\r\nHost: a\r\n\r\n",
        b"POST /first HTTP/1.1\r\nHost: a\r\nExpect: 100-continue\r\n\r\n",
        b"GET /first HTTP/1.1\r\nHost: a\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
        b"CONNECT a:443 HTTP/1.1\r\nHost: a:443\r\n\r\n",
    ];

    let mut buffer = vec![0; 4096];
    for first in FIRSTS {
        let name =
            String::from_utf8_lossy(&first[..first.iter().position(|&b| b == b'\r').unwrap()]);
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(first).expect("write");
        req.storage.write_all(SECOND).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert!(
            req.is_terminated(),
            "{name}: must end after its headers, got {:?}",
            req.parsing_phase
        );
        assert_eq!(req.body_size, BodySize::Empty, "{name}");
        assert!(end_of_headers_flags(&req).end_stream, "{name}");
        assert!(
            !req.blocks
                .iter()
                .any(|block| matches!(block, Block::Chunk(_))),
            "{name}: no body chunk"
        );
        assert_eq!(req.storage.unparsed_data(), SECOND, "{name}");
    }
}

#[test]
fn response_without_length_is_close_delimited() {
    // RFC 9112 §6.3 rule 8 is unchanged for responses: without Content-Length
    // or Transfer-Encoding the body runs until the connection closes, so every
    // byte is body and the message does not end.
    let mut buffer = vec![0; 4096];
    {
        let mut resp = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(&mut buffer[..])));
        resp.storage
            .write_all(b"HTTP/1.1 200 OK\r\n\r\nHello")
            .expect("write");
        h1::parse(&mut resp, &mut h1::NoCallbacks);
        assert_eq!(resp.parsing_phase, ParsingPhase::Body);
        assert_eq!(resp.body_size, BodySize::Empty);
        assert!(!end_of_headers_flags(&resp).end_stream);
        assert!(resp.storage.unparsed_data().is_empty());
        let buf = resp.storage.buffer();
        let body: Vec<u8> = resp
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Chunk(chunk) => Some(chunk.data.data(buf)),
                _ => None,
            })
            .flatten()
            .copied()
            .collect();
        assert_eq!(body, b"Hello");
    }
    // 1xx, 204 and 304 still end with their headers.
    for response in [
        &b"HTTP/1.1 100 Continue\r\n\r\n"[..],
        b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n",
        b"HTTP/1.1 204 No Content\r\n\r\n",
        b"HTTP/1.1 304 Not Modified\r\n\r\n",
    ] {
        let mut resp = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(&mut buffer[..])));
        resp.storage.write_all(response).expect("write");
        h1::parse(&mut resp, &mut h1::NoCallbacks);
        assert!(resp.is_terminated());
        assert_eq!(resp.body_size, BodySize::Length(0));
        assert!(end_of_headers_flags(&resp).end_stream);
    }
}

/// Parses `message` whole and returns the phase the parser stopped in.
fn phase_after(kind: Kind, message: &[u8]) -> ParsingPhase {
    let mut buffer = vec![0; 4096];
    let mut kawa = Kawa::new(kind, Buffer::new(SliceBuffer(&mut buffer[..])));
    kawa.storage.write_all(message).expect("write");
    h1::parse(&mut kawa, &mut h1::NoCallbacks);
    kawa.parsing_phase
}

/// Parses `message` one byte at a time and returns, with the phase the parser
/// stopped in, how many bytes it had been given when it first reported an
/// error.
fn phase_after_each_byte(kind: Kind, message: &[u8]) -> (ParsingPhase, Option<usize>) {
    let mut buffer = vec![0; 4096];
    let mut kawa = Kawa::new(kind, Buffer::new(SliceBuffer(&mut buffer[..])));
    let mut refused_at = None;
    for (given, byte) in message.iter().enumerate() {
        kawa.storage.write_all(&[*byte]).expect("write");
        h1::parse(&mut kawa, &mut h1::NoCallbacks);
        if kawa.is_error() && refused_at.is_none() {
            refused_at = Some(given + 1);
        }
    }
    (kawa.parsing_phase, refused_at)
}

fn is_error_in(phase: ParsingPhase, marker: ParsingPhaseMarker) -> bool {
    matches!(phase, ParsingPhase::Error { marker: found, .. } if found == marker)
}

#[test]
fn request_line_method_and_target_are_not_empty() {
    // RFC 9110 §5.6.2: a method is a token, `1*tchar`. RFC 9112 §3.2: none of
    // the four forms of a request-target is empty. The scanners take zero or
    // more characters, so ` / HTTP/1.1` and `GET  HTTP/1.1` were request
    // lines, routed (the second one as `/`) and forwarded as received.
    const REFUSED: &[&[u8]] = &[
        b" / HTTP/1.1\r\nHost: a\r\n\r\n",
        b"GET  HTTP/1.1\r\nHost: a\r\n\r\n",
        b"  HTTP/1.1\r\nHost: a\r\n\r\n",
    ];
    for request in REFUSED {
        let phase = phase_after(Kind::Request, request);
        assert!(
            is_error_in(phase, ParsingPhaseMarker::StatusLine),
            "{:?} must be refused on its request line, got {phase:?}",
            from_utf8(request)
        );
    }

    // The verdict needs the byte that ends the token and no more: an empty
    // method is known at the first space, an empty target at the second.
    let (phase, refused_at) = phase_after_each_byte(Kind::Request, REFUSED[0]);
    assert!(is_error_in(phase, ParsingPhaseMarker::StatusLine));
    assert_eq!(refused_at, Some(1));
    let (phase, refused_at) = phase_after_each_byte(Kind::Request, REFUSED[1]);
    assert!(is_error_in(phase, ParsingPhaseMarker::StatusLine));
    assert_eq!(refused_at, Some(b"GET  ".len()));

    // One character is a token, and `*` is a request-target. A request line
    // that arrives one byte at a time is never refused for a token that is
    // only not there yet.
    const ACCEPTED: &[&[u8]] = &[
        b"G / HTTP/1.1\r\nHost: a\r\n\r\n",
        b"OPTIONS * HTTP/1.1\r\nHost: a\r\n\r\n",
        b"GET / HTTP/1.1\r\nHost: a\r\n\r\n",
    ];
    for request in ACCEPTED {
        assert_eq!(
            phase_after(Kind::Request, request),
            ParsingPhase::Terminated,
            "{:?}",
            from_utf8(request)
        );
        assert_eq!(
            phase_after_each_byte(Kind::Request, request),
            (ParsingPhase::Terminated, None),
            "{:?}",
            from_utf8(request)
        );
    }
}

/// RFC 9112 §3.2: a request-target is a path, an absolute URL, the authority of a CONNECT, or the
/// `*` of an OPTIONS. A target in the form of another method is in none.
///
/// TO SEE THIS RED: in `process_headers`, take the whole target for the path where `parse_url`
/// finds no form.
#[test]
fn a_request_target_in_no_form_is_refused() {
    let phase = |method: &str, target: &str| {
        let request = format!("{method} {target} HTTP/1.1\r\nHost: a\r\n\r\n");
        phase_after(Kind::Request, request.as_bytes())
    };
    for (method, target) in [
        ("GET", "index.html"),
        ("GET", "?k=v"),
        ("GET", "*"),
        ("GET", "www.example.org"),
        ("GET", "www.example.org:80"),
        ("GET", "http:"),
        ("GET", "http:/index.html"),
        ("GET", "ht_tp://www.example.org/"),
        ("OPTIONS", "**"),
        ("OPTIONS", "*/index.html"),
        ("OPTIONS", "www.example.org:80"),
    ] {
        let phase = phase(method, target);
        assert!(
            matches!(
                phase,
                ParsingPhase::Error {
                    kind: ParsingErrorKind::Processing {
                        message: "Invalid URI"
                    },
                    ..
                }
            ),
            "{method} {target}: {phase:?}"
        );
    }
    for (method, target) in [
        ("GET", "/index.html"),
        ("GET", "http://www.example.org"),
        ("GET", "http://www.example.org:80/index.html"),
        ("OPTIONS", "*"),
        ("OPTIONS", "/index.html"),
        ("OPTIONS", "http://www.example.org"),
        ("CONNECT", "www.example.org:80"),
    ] {
        assert_eq!(
            phase(method, target),
            ParsingPhase::Terminated,
            "{method} {target}"
        );
    }
}

/// Another minor version is refused too, where RFC 9110 §2.5 reads HTTP/1.2 as HTTP/1.1.
///
/// TO SEE THIS RED: in `http_version`, take a `2` for the minor version as well.
#[test]
fn a_version_other_than_1_0_and_1_1_is_refused() {
    let request = |version: &str| format!("GET / {version}\r\nHost: a\r\n\r\n");
    let response = |version: &str| format!("{version} 204 No Content\r\n\r\n");
    for version in [
        "HTTP/1.2",
        "HTTP/1.9",
        "HTTP/1.",
        "HTTP/1.10",
        "HTTP/1.01",
        "HTTP/1",
        "HTTP/01.1",
        "HTTP/0.9",
        "HTTP/2.0",
        "HTTP/2",
        "http/1.1",
        "HTTPS/1.1",
        "ICY",
        "",
    ] {
        for (kind, message) in [
            (Kind::Request, request(version)),
            (Kind::Response, response(version)),
        ] {
            let phase = phase_after(kind, message.as_bytes());
            assert!(
                is_error_in(phase, ParsingPhaseMarker::StatusLine),
                "{message:?}: {phase:?}"
            );
        }
    }
    for version in ["HTTP/1.0", "HTTP/1.1"] {
        for (kind, message) in [
            (Kind::Request, request(version)),
            (Kind::Response, response(version)),
        ] {
            let phase = phase_after(kind, message.as_bytes());
            assert_eq!(phase, ParsingPhase::Terminated, "{message:?}");
        }
    }
}

#[test]
fn field_name_is_not_empty() {
    // RFC 9110 §5.1: a field name is a token. `: ab` was a header with an
    // empty name, kept in the message and forwarded as received. The same
    // parsers read the fields of a request, of a response and of a trailer
    // section.
    const REFUSED: &[(Kind, &[u8], ParsingPhaseMarker)] = &[
        (
            Kind::Request,
            b"GET / HTTP/1.1\r\nHost: a\r\n: ab\r\n\r\n",
            ParsingPhaseMarker::Headers,
        ),
        (
            Kind::Request,
            b"GET / HTTP/1.1\r\n: ab\r\nHost: a\r\n\r\n",
            ParsingPhaseMarker::Headers,
        ),
        (
            Kind::Request,
            b"GET / HTTP/1.1\r\nHost: a\r\n:\r\n\r\n",
            ParsingPhaseMarker::Headers,
        ),
        (
            Kind::Response,
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n: ab\r\n\r\n",
            ParsingPhaseMarker::Headers,
        ),
        (
            Kind::Request,
            b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n: ab\r\n\r\n",
            ParsingPhaseMarker::Trailers,
        ),
    ];
    for (kind, message, marker) in REFUSED {
        let phase = phase_after(*kind, message);
        assert!(
            is_error_in(phase, *marker),
            "{:?} must be refused in {marker:?}, got {phase:?}",
            from_utf8(message)
        );
        // Byte by byte, the line is refused at its colon: the error points at
        // the place the name should have been.
        let (phase, refused_at) = phase_after_each_byte(*kind, message);
        let name_at = message
            .windows(3)
            .position(|window| window == b"\n: " || window == b"\n:\r")
            .expect("the message holds a nameless line")
            + 1;
        assert_eq!(
            phase,
            ParsingPhase::Error {
                marker: *marker,
                kind: ParsingErrorKind::Consuming {
                    index: name_at as u32
                },
            },
            "{:?}",
            from_utf8(message)
        );
        assert_eq!(refused_at, Some(name_at + 1), "{:?}", from_utf8(message));
    }

    // A name of one character is a name, and the empty line that ends a
    // header or a trailer section is still that, whole or byte by byte.
    const ACCEPTED: &[(Kind, &[u8])] = &[
        (Kind::Request, b"GET / HTTP/1.1\r\nHost: a\r\nx: ab\r\n\r\n"),
        (
            Kind::Response,
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nx:\r\n\r\n",
        ),
        (
            Kind::Request,
            b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nx: ab\r\n\r\n",
        ),
    ];
    for (kind, message) in ACCEPTED {
        assert_eq!(
            phase_after(*kind, message),
            ParsingPhase::Terminated,
            "{:?}",
            from_utf8(message)
        );
        assert_eq!(
            phase_after_each_byte(*kind, message),
            (ParsingPhase::Terminated, None),
            "{:?}",
            from_utf8(message)
        );
    }
}

#[test]
fn field_name_is_ascii_with_or_without_tolerant_parsing() {
    // RFC 9110 §5.1: a field name is a token, and a token is ASCII. With
    // `tolerant-parsing`, a name could hold the bytes 0xA0 to 0xFF, as a
    // value can, and the line was forwarded as received. Python's
    // `http.server` ends the head at such a line: with `X\xE9: 1` before
    // `Content-Length`, it read the body as one more request (CWE-444).
    // The same parsers read the fields of a request, of a response and of a
    // trailer section.
    const HEADS: &[(Kind, &[u8], ParsingPhaseMarker)] = &[
        (
            Kind::Request,
            b"POST / HTTP/1.1\r\nHost: a\r\n",
            ParsingPhaseMarker::Headers,
        ),
        (
            Kind::Response,
            b"HTTP/1.1 200 OK\r\n",
            ParsingPhaseMarker::Headers,
        ),
        (
            Kind::Request,
            b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n",
            ParsingPhaseMarker::Trailers,
        ),
    ];
    for byte in 0x80..=0xFF {
        for (kind, head, marker) in HEADS {
            for (before, after) in [("", ""), ("", "x"), ("Content-Length", ""), ("x", "x")] {
                let name = [before.as_bytes(), &[byte], after.as_bytes()].concat();
                let message = [head, &name[..], b": 0\r\n\r\n"].concat();
                let phase = phase_after(*kind, &message);
                assert!(
                    is_error_in(phase, *marker),
                    "{} must be refused in {marker:?}, got {phase:?}",
                    message.escape_ascii()
                );
                let (phase, _) = phase_after_each_byte(*kind, &message);
                assert!(
                    is_error_in(phase, *marker),
                    "{} must be refused byte by byte, got {phase:?}",
                    message.escape_ascii()
                );
            }

            // In a value, the feature decides as before.
            let message = [head, &b"x: "[..], &[byte], b"\r\n\r\n"].concat();
            assert_eq!(
                is_error_in(phase_after(*kind, &message), *marker),
                byte < 0xA0 || cfg!(not(feature = "tolerant-parsing")),
                "{}",
                message.escape_ascii()
            );
        }
    }
}

#[test]
fn more_than_one_host_line_is_refused() {
    // RFC 9112 §3.2: a server MUST respond with 400 to a request that holds
    // more than one Host field line. Every Host line is elided and the first
    // one named the authority, so a second line was dropped without a trace.
    const REFUSED: &[&[u8]] = &[
        b"GET / HTTP/1.1\r\nHost: a.example\r\nHost: b.example\r\n\r\n",
        // two lines that agree are two lines
        b"GET / HTTP/1.1\r\nHost: a.example\r\nHost: a.example\r\n\r\n",
        b"GET / HTTP/1.1\r\nHost: a.example\r\nX-Between: 1\r\nhOsT: b.example\r\n\r\n",
        // the request line names the authority: the lines are counted all the same
        b"GET http://c.example/ HTTP/1.1\r\nHost: a.example\r\nHost: b.example\r\n\r\n",
    ];
    for request in REFUSED {
        let phase = phase_after(Kind::Request, request);
        assert_eq!(
            phase,
            ParsingPhase::Error {
                marker: ParsingPhaseMarker::Headers,
                kind: ParsingErrorKind::Processing {
                    message: "More than one Host header field"
                },
            },
            "{:?}",
            from_utf8(request)
        );
    }

    // One Host line names the authority, unless the request line does.
    for (request, expected) in [
        (
            &b"GET / HTTP/1.1\r\nHost: a.example\r\n\r\n"[..],
            &b"a.example"[..],
        ),
        (
            b"GET http://c.example/ HTTP/1.1\r\nHost: a.example\r\n\r\n",
            b"c.example",
        ),
    ] {
        let mut buffer = vec![0; 4096];
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(request).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert!(req.is_terminated(), "{:?}", from_utf8(request));
        let StatusLine::Request { authority, .. } = &req.detached.status_line else {
            panic!("a request has a request line");
        };
        assert_eq!(authority.data(req.storage.buffer()), expected);
    }

    // A response is not a request: Host means nothing there, and the lines
    // are elided as they always were.
    assert_eq!(
        phase_after(
            Kind::Response,
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nHost: a\r\nHost: b\r\n\r\n"
        ),
        ParsingPhase::Terminated
    );
}

#[test]
fn a_request_without_host_is_written_without_host() {
    // The parser accepts a request that names no authority: HTTP/1.0 asks for
    // none, and an HTTP/1.1 one is for the caller to refuse. The converter used
    // to write it anyway, and panicked on the Store that was not there.
    for (request, expected) in [
        (
            &b"GET / HTTP/1.0\r\n\r\n"[..],
            &b"GET / HTTP/1.0\r\n\r\n"[..],
        ),
        (
            b"POST /a HTTP/1.1\r\nContent-Length: 2\r\n\r\nok",
            b"POST /a HTTP/1.1\r\nContent-Length: 2\r\n\r\nok",
        ),
        // an empty Host names an authority that is empty: it is written
        (
            b"GET / HTTP/1.1\r\nHost:\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: \r\n\r\n",
        ),
        // the target alone names the authority
        (
            b"GET http://a.example/ HTTP/1.1\r\n\r\n",
            b"GET http://a.example/ HTTP/1.1\r\nHost: a.example\r\n\r\n",
        ),
    ] {
        let mut buffer = vec![0; 4096];
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(request).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        assert!(req.is_terminated(), "{:?}", from_utf8(request));
        req.prepare(&mut h1::BlockConverter);
        let written: Vec<u8> = req
            .as_io_slice()
            .iter()
            .flat_map(|slice| slice.iter().copied())
            .collect();
        assert_eq!(from_utf8(&written), from_utf8(expected));
    }
}

#[test]
fn a_status_code_is_three_digits() {
    // RFC 9112 §4. `u16::from_str` also accepts a leading '+', so `+20` used to
    // be the code 20, and was forwarded as it came.
    for status in ["+20", "-20", "20 ", " 20", "2 0", "0x5", "2e2", "2\u{b2}"] {
        let response = format!("HTTP/1.1 {status} OK\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(
            phase_after(Kind::Response, response.as_bytes()).marker(),
            ParsingPhaseMarker::Error,
            "{status:?}"
        );
    }
    for (status, expected) in [("200", 200), ("099", 99), ("000", 0), ("999", 999)] {
        let response = format!("HTTP/1.1 {status} OK\r\nContent-Length: 0\r\n\r\n");
        let mut buffer = vec![0; 4096];
        let mut res = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(&mut buffer[..])));
        res.storage.write_all(response.as_bytes()).expect("write");
        h1::parse(&mut res, &mut h1::NoCallbacks);
        assert!(res.is_terminated(), "{status:?}");
        assert!(
            matches!(res.detached.status_line, StatusLine::Response { code, .. } if code == expected),
            "{status:?}: {:?}",
            res.detached.status_line
        );
    }
}

#[test]
fn a_cookie_line_goes_with_its_last_crumb() {
    // A proxy elides the crumbs that are its own. The line used to stay when
    // they were the only ones, as a `Cookie: ` with nothing behind it.
    fn written_without(elided: &[&str]) -> String {
        const REQUEST: &[u8] =
            b"GET / HTTP/1.1\r\nHost: a\r\nCookie: a=1; b=2\r\nVia: c\r\nCookie: d=4\r\n\r\n";
        let mut buffer = vec![0; 4096];
        let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
        req.storage.write_all(REQUEST).expect("write");
        h1::parse(&mut req, &mut h1::NoCallbacks);
        for crumb in &mut req.detached.jar {
            let key = from_utf8(crumb.key.data(req.storage.buffer())).expect("ASCII");
            if elided.contains(&key) {
                crumb.elide();
            }
        }
        req.prepare(&mut h1::BlockConverter);
        let written = req
            .as_io_slice()
            .iter()
            .flat_map(|slice| slice.iter().copied())
            .collect();
        String::from_utf8(written).expect("ASCII")
    }
    for (elided, cookies) in [
        (&[][..], "Cookie: a=1; b=2; d=4\r\n"),
        (&["a"][..], "Cookie: b=2; d=4\r\n"),
        (&["b", "d"][..], "Cookie: a=1\r\n"),
        (&["a", "b", "d"][..], ""),
    ] {
        assert_eq!(
            written_without(elided),
            format!("GET / HTTP/1.1\r\nHost: a\r\n{cookies}Via: c\r\n\r\n"),
            "without {elided:?}"
        );
    }
}

/// What a converter writes of the start of a request, then the bytes that are not parsed.
fn written_and_unparsed(came: &str) -> [String; 2] {
    let mut buffer = vec![0; 4096];
    let mut kawa = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
    kawa.storage.write_all(came.as_bytes()).expect("write");
    h1::parse(&mut kawa, &mut h1::NoCallbacks);
    kawa.prepare(&mut h1::BlockConverter);
    let mut written = Vec::new();
    for part in kawa.as_io_slice() {
        written.extend_from_slice(&part);
    }
    [&written, kawa.storage.unparsed_data()].map(|part| from_utf8(part).expect("UTF-8").to_owned())
}

/// A server may agree to an upgrade before it has the whole request, and what comes next goes
/// through a tunnel as it is (RFC 9110 §7.8). So what was written and what is not parsed make up
/// what came, wherever the body is cut.
///
/// TO SEE THIS RED: in `h1::parse`, write the line end of a chunk once its data is complete, and
/// read it with the header of the next one. The two of them then make an empty line.
#[test]
fn a_chunked_body_is_handed_over_from_any_byte() {
    let head = "POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n";
    let message = format!("{head}5\r\nhello\r\n1\r\n-\r\n0\r\nA: b\r\n\r\nthe next protocol");
    for came in head.len()..=message.len() {
        let handed_over = written_and_unparsed(&message[..came]).concat();
        assert_eq!(handed_over, message[..came], "{came} bytes came");
    }
}

/// The reader of a chunk without its line end must not take it for a whole one.
///
/// TO SEE THIS RED: as for the test above.
#[test]
fn a_chunk_is_not_ended_for_its_sender() {
    let head = "POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n";
    for wrong in ["0\r\n\r\n", "\r0\r\n\r\n", "\n0\r\n\r\n"] {
        let came = format!("{head}5\r\nhello{wrong}");
        let expected = [format!("{head}5\r\nhello"), wrong.to_owned()];
        assert_eq!(written_and_unparsed(&came), expected);
        assert!(is_error_in(
            phase_after(Kind::Request, came.as_bytes()),
            ParsingPhaseMarker::Chunks
        ));
    }
}

/// The size of a chunk is digits that make a number the machine can hold, then the end of the line.
/// RFC 9112 §7.1.1 has a recipient ignore an extension. It is refused here: readers do not agree on
/// where one ends.
///
/// TO SEE THIS RED: in `parse_chunk_header`, skip what comes before the line end; or in
/// `chunk_size`, take `usize::MAX` for the numbers above it.
#[test]
fn a_chunk_size_is_a_number_and_nothing_else() {
    let phase = |kind: Kind, body: &str| {
        let start = match kind {
            Kind::Request => "POST / HTTP/1.1\r\nHost: a\r\n",
            Kind::Response => "HTTP/1.1 200 OK\r\n",
        };
        let message = format!("{start}Transfer-Encoding: chunked\r\n\r\n{body}");
        phase_after(kind, message.as_bytes())
    };
    let largest = format!("{:x}", usize::MAX);
    let one_more = format!("1{}", "0".repeat(largest.len()));
    for size in [
        "5;a",
        "5;a=b",
        "5;a=\"b\"",
        "5;",
        "5 ;a=b",
        "5 ",
        "5\t",
        " 5",
        "+5",
        "-5",
        "0x5",
        "g",
        "",
        "5\n",
        "5;a\nb",
        one_more.as_str(),
        "fffffffffffffffffffffffffffffffffffffffff",
    ] {
        for kind in [Kind::Request, Kind::Response] {
            for body in [
                format!("{size}\r\nhello\r\n0\r\n\r\n"),
                format!("5\r\nhello\r\n{size}\r\nhello\r\n0\r\n\r\n"),
            ] {
                let phase = phase(kind, &body);
                assert!(
                    is_error_in(phase, ParsingPhaseMarker::Chunks),
                    "{kind:?} {body:?}: {phase:?}"
                );
            }
        }
    }
    for kind in [Kind::Request, Kind::Response] {
        for last in ["0;a", "0;a=b", "0 ", "000;"] {
            let phase = phase(kind, &format!("5\r\nhello\r\n{last}\r\n\r\n"));
            assert!(
                is_error_in(phase, ParsingPhaseMarker::Chunks),
                "{kind:?} {last:?}: {phase:?}"
            );
        }
        // However many digits it has.
        let zeros = "0".repeat(100);
        for size in ["5", "05", &format!("{zeros}5")] {
            let body = format!("{size}\r\nhello\r\n{zeros}\r\n\r\n");
            assert_eq!(
                phase(kind, &body),
                ParsingPhase::Terminated,
                "{kind:?} {body:?}"
            );
        }
        assert_eq!(
            phase(kind, &format!("{largest}\r\nhello")),
            ParsingPhase::Chunks { first: false },
            "{kind:?}: a chunk that goes on"
        );
    }
}

#[test]
fn malformed_cookies_separator() {
    const REQUEST: &[u8] = b"\
GET /cookies HTTP/1.1\r\n\
Host: www.bad.com\r\n\
Cookie: a=1; b=2;c=3; foo; ==bar=\r\n\r\n0\r\n\r\n";

    let mut buffer = vec![0; 4096];
    let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
    req.storage.write_all(REQUEST).expect("write");
    h1::parse(&mut req, &mut h1::NoCallbacks);
    kawa::debug_kawa(&req);
    // No Content-Length or Transfer-Encoding: the request ends with its
    // headers (RFC 9112 §6.3 rule 7), so the trailing bytes are not its body.
    assert!(req.is_terminated());
    assert_eq!(req.storage.unparsed_data(), b"0\r\n\r\n");
    for (i, (k, v)) in [
        ("a", "1"),
        ("b", "2"),
        ("c", "3"),
        ("", "foo"),
        ("", "=bar="),
    ]
    .into_iter()
    .enumerate()
    {
        let crumb = &req.detached.jar[i];
        let key = from_utf8(crumb.key.data(REQUEST));
        let val = from_utf8(crumb.val.data(REQUEST));
        assert_eq!(Ok(k), key);
        assert_eq!(Ok(v), val);
    }
}

#[test]
fn spaces_in_cookie() {
    const REQUEST: &[u8] = b"\
GET /cookies HTTP/1.1\r\n\
Host: www.bad.com\r\n\
Cookie: a=b;  c d e  = fg h ;i=j;  k   l=  mn  \r\n\r\n0\r\n\r\n";

    let mut buffer = vec![0; 4096];
    let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
    req.storage.write_all(REQUEST).expect("write");
    h1::parse(&mut req, &mut h1::NoCallbacks);
    kawa::debug_kawa(&req);
    // No Content-Length or Transfer-Encoding: the request ends with its
    // headers (RFC 9112 §6.3 rule 7), so the trailing bytes are not its body.
    assert!(req.is_terminated());
    assert_eq!(req.storage.unparsed_data(), b"0\r\n\r\n");
    for (i, (k, v)) in [
        ("a", "b"),
        ("c d e  ", " fg h "),
        ("i", "j"),
        ("k   l", "  mn  "),
    ]
    .into_iter()
    .enumerate()
    {
        let crumb = &req.detached.jar[i];
        let key = from_utf8(crumb.key.data(REQUEST));
        let val = from_utf8(crumb.val.data(REQUEST));
        assert_eq!(Ok(k), key);
        assert_eq!(Ok(v), val);
    }
}

/// Consume a prefix of an owned store, then exactly its remainder, then a store boundary plus
/// some bytes of the next store. A non-zero store index must not make `Store::consume`
/// underflow when the amount covers the remainder but not the whole allocation.
fn consume_owned_store_with_index(store: fn(&[u8]) -> Store) {
    let mut buffer = [0; 64];
    let mut kawa = Kawa::new(Kind::Response, Buffer::new(SliceBuffer(&mut buffer[..])));

    kawa.push_out(store(b"0123456789"));
    kawa.consume(4);
    kawa.consume(6);
    assert_eq!(kawa.out.len(), 0);

    kawa.push_out(store(b"0123456789"));
    kawa.push_out(store(b"abcdef"));
    kawa.consume(4);
    kawa.consume(8);
    assert_eq!(kawa.out.len(), 1);
    match kawa.out.iter().next() {
        Some(OutBlock::Store(store)) => assert_eq!(store.data(&[]), b"cdef"),
        other => panic!("unexpected out block: {other:?}"),
    }
}

#[test]
fn consume_alloc_store_with_index() {
    consume_owned_store_with_index(Store::from_slice);
}

#[cfg(feature = "rc-alloc")]
#[test]
fn consume_shared_store_with_index() {
    consume_owned_store_with_index(|data| Store::Shared(std::rc::Rc::from(data), 0));
}

/// Header lines are read in order, elided ones left out, trailers included. A
/// name is found in any case, the first of its lines in the head answering: a
/// trailer is no header.
#[test]
fn header_lines_are_the_ones_a_converter_writes() {
    const REQUEST: &[u8] = b"\
GET / HTTP/1.1\r\n\
Host: a.test\r\n\
Cookie: a=1\r\n\
X-A: 1\r\n\
X-Empty:\r\n\
x-a: 2\r\n\
Transfer-Encoding: chunked\r\n\r\n\
0\r\nX-Trailer: 3\r\n\r\n";

    let mut buffer = vec![0; 4096];
    let mut req = Kawa::new(Kind::Request, Buffer::new(SliceBuffer(&mut buffer[..])));
    req.storage.write_all(REQUEST).expect("write");
    h1::parse(&mut req, &mut h1::NoCallbacks);
    assert!(req.is_terminated());
    let lines = |req: &Kawa<SliceBuffer>| {
        req.header_lines()
            .map(|(key, value)| {
                format!("{}={}", from_utf8(key).unwrap(), from_utf8(value).unwrap())
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        lines(&req),
        [
            "X-A=1",
            "X-Empty=",
            "x-a=2",
            "Transfer-Encoding=chunked",
            "X-Trailer=3"
        ]
    );
    assert_eq!(req.header(b"x-A"), Some(&b"1"[..]));
    assert_eq!(req.header(b"x-empty"), Some(&b""[..]));
    assert_eq!(req.header(b"host"), None, "it is in the status line");
    assert_eq!(req.header(b"cookie"), None, "it is in the jar");
    assert_eq!(req.header(b"x-trailer"), None, "it is behind the body");

    // A line whose value has no bytes at all is still a line.
    for block in &mut req.blocks {
        if let Block::Header(header) = block {
            if header.is_elided() {
                continue;
            }
            if header.key.data(req.storage.buffer()) == b"X-A" {
                header.elide();
            } else {
                header.val = Store::Empty;
            }
        }
    }
    assert_eq!(
        req.header(b"X-A"),
        Some(&b""[..]),
        "the second line answers"
    );
    assert_eq!(lines(&req).len(), 4);
}
