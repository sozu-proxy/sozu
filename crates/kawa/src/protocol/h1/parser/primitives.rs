use nom::{
    bytes::{
        complete::{tag as tag_complete, take_while as take_while_complete},
        streaming::{tag, take, take_while},
    },
    character::{
        complete::char as char_complete,
        streaming::{char, hex_digit1, one_of},
    },
    combinator::opt,
    error::{make_error, ErrorKind as NomErrorKind, ParseError},
    AsChar, Err as NomError, IResult, Parser,
};

use super::scanner::{Detected, Scanner};
use crate::{
    compile_lookup, make_char_table,
    protocol::field::compare_no_case,
    storage::{Store, Version},
};

fn error_position<I, E: ParseError<I>>(i: I, kind: NomErrorKind) -> NomError<E> {
    NomError::Error(make_error(i, kind))
}

/// A set of rules to decide if a character is valid or not
pub struct CharLookup {
    pub(super) ranges: CharRanges,
    pub(super) table: CharTable,
    pub(super) len: i32,
}

/// Character lookup table, it indicates for each character if it passes or not
#[repr(align(16))]
pub struct CharTable([bool; 256]);

impl std::ops::Deref for CharTable {
    type Target = [bool; 256];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Character invalid ranges, defines up to 8 ranges of invalid characters
#[repr(align(16))]
pub struct CharRanges([u8; 16]);

impl std::ops::Deref for CharRanges {
    type Target = [u8; 16];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

//////////////////////////////////////////////////
// STREAMING PARSERS
//////////////////////////////////////////////////

#[cfg(not(feature = "tolerant-parsing"))]
const LAST_INVALID_CHAR: u8 = 0xFF;
#[cfg(feature = "tolerant-parsing")]
const LAST_INVALID_CHAR: u8 = 0x9F;

/*
    Creates a tchar module for parsing http methods.

    Control characters
   \0                   \a \b \t \n \v \f \r
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,

    Visible characters
   SP  !  "  #  $  %  &  '  (  )  *  +  ,  -  .  /
    0, 1, X, 1, 1, 1, 1, 1, 0, 0, 1, 1, 0, 1, 1, X,
    0  1  2  3  4  5  6  7  8  9  :  ;  <  =  >  ?
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0,
    @  A  B  C  D  E  F  G  H  I  J  K  L  M  N  O
    0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    P  Q  R  S  T  U  V  W  X  Y  Z  [  \  ]  ^  _
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 1, 1,
    `  a  b  c  d  e  f  g  h  i  j  k  l  m  n  o
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    p  q  r  s  t  u  v  w  x  y  z  {  |  }  ~
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 1, 0, 1, 0,

    note: _mm_cmpestri can only hold 8 ranges, " and / are invalid tchars but will slip through.
    It should be acceptable as tchars are delimited by spaces or colons and Kawa is not an HTTP
    validator, it parses the strict minimum to extract an higher representation. Nonetheless, the
    parsers are strict enough to ensure all slices are valid UTF-8, so from_utf8_uncheck can be
    used on them. This does not hold with the tolerant-parsing feature, which accepts the bytes
    0xA0 to 0xFF in any order.
*/
compile_lookup!(pub tchar => [0x00..0x20, b'('..b')', b'['..b']', b'{', b'}', b',', b':'..b'@', 0x7F..LAST_INVALID_CHAR]);

/*
    Creates a name_char module for parsing header keys.

    It is tchar without the bytes 0xA0 to 0xFF that the tolerant-parsing feature adds: a field name
    is ASCII in both modes (RFC 9110 5.1). Peers read a line with another name in different ways.
    Some of them end the head at that line, and take the fields that follow, Content-Length among
    them, for the start of the body: they find another message in the bytes of this one.
*/
compile_lookup!(pub name_char => [0x00..0x20, b'('..b')', b'['..b']', b'{', b'}', b',', b':'..b'@', 0x7F..0xFF]);

/*
    Creates a vchar module for preparsing URIs.

    Control characters
   \0                   \a \b \t \n \v \f \r
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,

    Visible characters
   SP  !  "  #  $  %  &  '  (  )  *  +  ,  -  .  /
    0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    0  1  2  3  4  5  6  7  8  9  :  ;  <  =  >  ?
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    @  A  B  C  D  E  F  G  H  I  J  K  L  M  N  O
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    P  Q  R  S  T  U  V  W  X  Y  Z  [  \  ]  ^  _
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    `  a  b  c  d  e  f  g  h  i  j  k  l  m  n  o
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    p  q  r  s  t  u  v  w  x  y  z  {  |  }  ~
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0,
*/
compile_lookup!(pub vchar => [0x00..0x20, 0x7F..LAST_INVALID_CHAR]);

/*
    Creates a ck_char and cv_char module for parsing cookie keys and values respectively.

    Control characters
   \0                   \a \b \t \n \v \f \r
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,

    Visible characters
   SP  !  "  #  $  %  &  '  (  )  *  +  ,  -  .  /
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    0  1  2  3  4  5  6  7  8  9  :  ;  <  =  >  ?
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 1, ?, 1, 1,
    @  A  B  C  D  E  F  G  H  I  J  K  L  M  N  O
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    P  Q  R  S  T  U  V  W  X  Y  Z  [  \  ]  ^  _
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    `  a  b  c  d  e  f  g  h  i  j  k  l  m  n  o
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    p  q  r  s  t  u  v  w  x  y  z  {  |  }  ~
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0,

    note: cookie values can contain equal signs and spaces, not keys.
*/
compile_lookup!(pub ck_char => [0x00..0x1F, b';', b'=', 0x7F..LAST_INVALID_CHAR]);
compile_lookup!(pub cv_char => [0x00..0x1F, b';', 0x7F..LAST_INVALID_CHAR]);

/*
    Creates a achar module for parsing header values and http reasons.

    Control characters
   \0                   \a \b \t \n \v \f \r
    0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,

    Visible characters
   SP  !  "  #  $  %  &  '  (  )  *  +  ,  -  .  /
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    0  1  2  3  4  5  6  7  8  9  :  ;  <  =  >  ?
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    @  A  B  C  D  E  F  G  H  I  J  K  L  M  N  O
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    P  Q  R  S  T  U  V  W  X  Y  Z  [  \  ]  ^  _
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    `  a  b  c  d  e  f  g  h  i  j  k  l  m  n  o
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
    p  q  r  s  t  u  v  w  x  y  z  {  |  }  ~
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0,
*/
compile_lookup!(pub achar => [0x00..0x08, 0x0A..0x1F, 0x7F..LAST_INVALID_CHAR]);

#[inline]
fn space(i: &[u8]) -> IResult<&[u8], char> {
    char(' ').parse(i)
}

#[inline]
pub fn crlf(i: &[u8]) -> IResult<&[u8], &[u8]> {
    tag(&b"\r\n"[..]).parse(i)
}

#[inline]
fn http_version(i: &[u8]) -> IResult<&[u8], Version> {
    let (i, _) = tag(&b"HTTP/1."[..]).parse(i)?;
    let (i, minor) = one_of("01").parse(i)?;

    Ok((
        i,
        if minor == '0' {
            Version::V10
        } else {
            Version::V11
        },
    ))
}

#[inline]
fn http_status(i: &[u8]) -> IResult<&[u8], (&[u8], u16)> {
    let (i, status) = take(3usize).parse(i)?;
    // RFC 9112 §4: status-code = 3DIGIT. `u16::from_str` also accepts a leading
    // '+', and the status is forwarded with its original spelling.
    let code = status.iter().try_fold(0, |code, digit| {
        digit
            .is_ascii_digit()
            .then(|| code * 10 + u16::from(digit - b'0'))
    });
    match code {
        Some(code) => Ok((i, (status, code))),
        None => Err(error_position(i, NomErrorKind::MapRes)),
    }
}

/// Refuses a token that holds no character.
///
/// The scanners above take zero or more characters, and the grammar wants at
/// least one for a method and a field name (RFC 9110 §5.6.2, `token = 1*tchar`)
/// and for a request-target (RFC 9112 §3.2, none of whose four forms is empty).
/// The token is only known to be empty once the byte that ends it has been
/// read, so this is never a verdict on a line that is still arriving. The
/// error points at the place the token should have been.
#[inline]
fn at_least_one(token: &[u8]) -> Result<(), NomError<nom::error::Error<&[u8]>>> {
    if token.is_empty() {
        return Err(error_position(token, NomErrorKind::TakeWhile1));
    }
    Ok(())
}

/// parse first line of HTTP request into RawStatusLine, including terminating CRLF
///
/// An empty method (` / HTTP/1.1`) or an empty request-target (`GET  HTTP/1.1`)
/// is an error: neither is a request line, and a message that carried one was
/// forwarded with it.
///
/// example: `GET www.clever.cloud.com HTTP/1.1\r\n`
#[inline]
#[allow(clippy::type_complexity)]
pub fn parse_request_line(i: &[u8]) -> IResult<&[u8], (&[u8], &[u8], Version)> {
    parse_request_line_in(Detected, i)
}

#[inline(always)]
#[allow(clippy::type_complexity)]
pub(crate) fn parse_request_line_in<S: Scanner>(
    scanner: S,
    i: &[u8],
) -> IResult<&[u8], (&[u8], &[u8], Version)> {
    let (i, method) = scanner.take_while::<tchar::Class>(i)?;
    let (i, _) = space(i)?;
    at_least_one(method)?;
    let (i, uri) = scanner.take_while::<vchar::Class>(i)?;
    let (i, _) = space(i)?;
    at_least_one(uri)?;
    let (i, version) = http_version(i)?;
    let (i, _) = crlf(i)?;
    Ok((i, (method, uri, version)))
}

/// parse first line of HTTP response into RawStatusLine, including terminating CRLF
///
/// example: `HTTP/1.1 200 OK\r\n`
#[inline]
#[allow(clippy::type_complexity)]
pub fn parse_response_line(i: &[u8]) -> IResult<&[u8], (Version, &[u8], u16, &[u8])> {
    parse_response_line_in(Detected, i)
}

#[inline(always)]
#[allow(clippy::type_complexity)]
pub(crate) fn parse_response_line_in<S: Scanner>(
    scanner: S,
    i: &[u8],
) -> IResult<&[u8], (Version, &[u8], u16, &[u8])> {
    let (i, version) = http_version(i)?;
    let (i, _) = space(i)?;
    let (i, (status, code)) = http_status(i)?;
    let (i, _) = space(i)?;
    let (i, reason) = scanner.take_while::<achar::Class>(i)?;
    let (i, _) = crlf(i)?;
    Ok((i, (version, status, code, reason)))
}

/// parse a HTTP header, including terminating CRLF
/// Trims leading and trailing optional whitespace (OWS) as defined by
/// RFC 9110 §5.6.3: space (0x20) and horizontal tab (0x09).
#[inline]
pub fn trim_ows(mut data: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] = data {
        data = rest;
    }
    while let [rest @ .., b' ' | b'\t'] = data {
        data = rest;
    }
    data
}

/// if it is a cookie header, nothing is returned and parse_single_crumb should be called
///
/// example: `Content-Length: 42\r\n`
#[inline]
#[allow(clippy::type_complexity)]
pub fn parse_header_or_cookie(i: &[u8]) -> IResult<&[u8], Option<(&[u8], &[u8])>> {
    parse_header_or_cookie_in(Detected, i)
}

#[inline(always)]
#[allow(clippy::type_complexity)]
pub(crate) fn parse_header_or_cookie_in<S: Scanner>(
    scanner: S,
    i: &[u8],
) -> IResult<&[u8], Option<(&[u8], &[u8])>> {
    let (i, key) = scanner.take_while::<name_char::Class>(i)?;
    let (i, _) = tag(&b":"[..]).parse(i)?;
    // `: value` is not a field line: a field name is a token.
    at_least_one(key)?;
    let (i, _) = take_while(AsChar::is_space).parse(i)?;
    if compare_no_case(key, b"cookie") {
        return Ok((i, None));
    }
    let (i, val) = scanner.take_while::<achar::Class>(i)?;
    let (i, _) = crlf(i)?;
    Ok((i, Some((key, trim_ows(val)))))
}

/// parse a HTTP header, including terminating CRLF
/// note: treat cookie headers as regular headers
///
/// example: `Content-Length: 42\r\n`
#[inline]
pub fn parse_header(i: &[u8]) -> IResult<&[u8], (&[u8], &[u8])> {
    parse_header_in(Detected, i)
}

#[inline(always)]
pub(crate) fn parse_header_in<S: Scanner>(scanner: S, i: &[u8]) -> IResult<&[u8], (&[u8], &[u8])> {
    let (i, key) = scanner.take_while::<name_char::Class>(i)?;
    let (i, _) = tag(&b":"[..]).parse(i)?;
    // `: value` is not a field line: a field name is a token.
    at_least_one(key)?;
    let (i, _) = take_while(AsChar::is_space).parse(i)?;
    let (i, val) = scanner.take_while::<achar::Class>(i)?;
    let (i, _) = crlf(i)?;
    Ok((i, (key, trim_ows(val))))
}

/// parse a single crumb from a Cookie header
///
/// examples:
/// ```txt
/// crumb=0          -> ("crumb", "0")
/// crumb=1; crumb=2 -> ("crumb", "1")
/// ```
#[inline]
#[allow(clippy::type_complexity)]
pub fn parse_single_crumb(i: &[u8], first: bool) -> IResult<&[u8], (&[u8], &[u8])> {
    parse_single_crumb_in(Detected, i, first)
}

#[inline(always)]
#[allow(clippy::type_complexity)]
pub(crate) fn parse_single_crumb_in<S: Scanner>(
    scanner: S,
    i: &[u8],
    first: bool,
) -> IResult<&[u8], (&[u8], &[u8])> {
    let i = if !first {
        let (i, _) = (tag(&b";"[..]), take_while(AsChar::is_space)).parse(i)?;
        i
    } else {
        i
    };
    let (i, key) = scanner.take_while::<ck_char::Class>(i)?;
    // The crumb without `=`: `i` still holds the byte that ended the scan.
    let Some(i) = i.strip_prefix(b"=") else {
        return Ok((i, (&key[..0], key)));
    };
    let (i, val) = scanner.take_while::<cv_char::Class>(i)?;
    Ok((i, (key, val)))
}

//////////////////////////////////////////////////
// COMPLETE PARSERS
//////////////////////////////////////////////////

#[rustfmt::skip]
const SCHEME_CHAR_MAP: CharTable = make_char_table![
    // Control characters
// \0                   \a \b \t \n \v \f \r
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
//                                  \e
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,

    // Visible characters
// SP  !  "  #  $  %  &  '  (  )  *  +  ,  -  .  /
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 1, 1, 0,
//  0  1  2  3  4  5  6  7  8  9  :  ;  <  =  >  ?
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0,
//  @  A  B  C  D  E  F  G  H  I  J  K  L  M  N  O
    0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
//  P  Q  R  S  T  U  V  W  X  Y  Z  [  \  ]  ^  _
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0,
//  `  a  b  c  d  e  f  g  h  i  j  k  l  m  n  o
    0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
//  p  q  r  s  t  u  v  w  x  y  z  {  |  }  ~
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0,

    // Non ascii characters
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

#[rustfmt::skip]
const AUTHORITY_CHAR_MAP: CharTable = make_char_table![
    // Control characters
// \0                   \a \b \t \n \v \f \r
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
//                                  \e
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,

    // Visible characters
// SP  !  "  #  $  %  &  '  (  )  *  +  ,  -  .  /
    0, 1, 1, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0,
//  0  1  2  3  4  5  6  7  8  9  :  ;  <  =  >  ?
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0,
//  @  A  B  C  D  E  F  G  H  I  J  K  L  M  N  O
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
//  P  Q  R  S  T  U  V  W  X  Y  Z  [  \  ]  ^  _
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
//  `  a  b  c  d  e  f  g  h  i  j  k  l  m  n  o
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
//  p  q  r  s  t  u  v  w  x  y  z  {  |  }  ~
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0,

    // Non ascii characters
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

#[rustfmt::skip]
const USERINFO_CHAR_MAP: CharTable = make_char_table![
    // Control characters
// \0                   \a \b \t \n \v \f \r
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
//                                  \e
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,

    // Visible characters
// SP  !  "  #  $  %  &  '  (  )  *  +  ,  -  .  /
    0, 1, 1, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0,
//  0  1  2  3  4  5  6  7  8  9  :  ;  <  =  >  ?
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0,
//  @  A  B  C  D  E  F  G  H  I  J  K  L  M  N  O
    0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
//  P  Q  R  S  T  U  V  W  X  Y  Z  [  \  ]  ^  _
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 1, 1, 1,
//  `  a  b  c  d  e  f  g  h  i  j  k  l  m  n  o
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
//  p  q  r  s  t  u  v  w  x  y  z  {  |  }  ~
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0,

    // Non ascii characters
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

#[inline]
fn is_scheme_char(i: u8) -> bool {
    SCHEME_CHAR_MAP[i as usize]
}
#[inline]
fn is_authority_char(i: u8) -> bool {
    AUTHORITY_CHAR_MAP[i as usize]
}
#[inline]
fn is_userinfo_char(i: u8) -> bool {
    USERINFO_CHAR_MAP[i as usize]
}

#[inline]
pub fn chunk_size(i: &[u8]) -> IResult<&[u8], (&[u8], usize)> {
    let (i, size_hexa) = hex_digit1(i)?;
    let size = std::str::from_utf8(size_hexa)
        .ok()
        .and_then(|chunk_size| usize::from_str_radix(chunk_size, 16).ok());

    match size {
        Some(size) => Ok((i, (size_hexa, size))),
        None => Err(error_position(i, NomErrorKind::MapRes)),
    }
}

/// Unless the chunk is the `first` one, read the line end of the chunk before it too.
/// [`super::parse`] reads that one apart, as soon as it comes.
#[inline]
pub fn parse_chunk_header(first: bool, i: &[u8]) -> IResult<&[u8], (&[u8], usize)> {
    if first {
        let (i, size) = chunk_size(i)?;
        let (i, _) = crlf(i)?;
        Ok((i, size))
    } else {
        let (i, _) = crlf(i)?;
        let (i, size) = chunk_size(i)?;
        let (i, _) = crlf(i)?;
        Ok((i, size))
    }
}

#[inline]
fn userinfo(i: &[u8]) -> IResult<&[u8], &[u8]> {
    let (i, userinfo) = take_while_complete(is_userinfo_char).parse(i)?;
    let (i, _) = char_complete('@').parse(i)?;
    Ok((i, userinfo))
}

/// ```txt
/// server-wide:         OPTIONS * HTTP/1.1                                      -> (Empty, "*")
/// origin:              OPTIONS /index.html                                     -> (Empty, "/index.html")
/// absolute+empty path: OPTIONS http://www.example.org:8001 HTTP/1.1            -> ("www.example.org:8001", "*")
/// absolute+path:       OPTIONS http://www.example.org:8001/index.html HTTP/1.1 -> ("www.example.org:8001", "/index.html")
/// ```
#[inline]
fn parse_asterisk_form<'a>(buffer: &[u8], i: &'a [u8]) -> IResult<&'a [u8], (Store, Store)> {
    if i == b"*" {
        Ok((i, (Store::Empty, Store::Static(b"*"))))
    } else if i[0] == b'/' {
        parse_origin_form(buffer, i)
    } else {
        parse_absolute_form(buffer, i, b"*")
    }
}
/// ```txt
/// www.example.org:8001 -> ("www.example.org:8001", "/")
/// ```
#[inline]
fn parse_authority_form<'a>(buffer: &[u8], i: &'a [u8]) -> IResult<&'a [u8], (Store, Store)> {
    Ok((&[], (Store::new_slice(buffer, i), Store::Static(b"/"))))
}
/// ```txt
/// /index.html?k=v#h -> (Empty, "/index.html?k=v#h")
/// ```
#[inline]
fn parse_origin_form<'a>(buffer: &[u8], i: &'a [u8]) -> IResult<&'a [u8], (Store, Store)> {
    Ok((&[], (Store::Empty, Store::new_slice(buffer, i))))
}
/// ```txt
/// http://www.example.org:8001                            -> ("www.example.org:8001", "/")
/// http://www.example.org:8001?k=v#h                      -> ("www.example.org:8001", "?k=v#h")
/// http://www.example.org:8001/index.html?k=v#h           -> ("www.example.org:8001", "/index.html?k=v#h")
/// http://user:pass@www.example.org:8001/index.html?k=v#h -> ("www.example.org:8001", "/index.html?k=v#h")
/// ```
#[inline]
fn parse_absolute_form<'a>(
    buffer: &[u8],
    i: &'a [u8],
    empty_path_replacer: &'static [u8],
) -> IResult<&'a [u8], (Store, Store)> {
    let (i, _scheme) = take_while_complete(is_scheme_char).parse(i)?;
    let (i, _) = tag_complete(&b"://"[..]).parse(i)?;
    let (i, _userinfo) = opt(userinfo).parse(i)?;
    let (path, authority) = take_while_complete(is_authority_char).parse(i)?;

    let authority = Store::new_slice(buffer, authority);
    let path = if path.is_empty() {
        Store::Static(empty_path_replacer)
    } else {
        Store::new_slice(buffer, path)
    };
    Ok((&[], (authority, path)))
}

#[inline]
pub fn parse_url(buffer: &[u8], method: &[u8], i: &[u8]) -> Option<(Store, Store)> {
    if i.is_empty() {
        return Some((Store::Empty, Store::Static(b"/")));
    }
    let url = if compare_no_case(method, b"OPTIONS") {
        parse_asterisk_form(buffer, i)
    } else if compare_no_case(method, b"CONNECT") {
        parse_authority_form(buffer, i)
    } else if i[0] == b'/' {
        parse_origin_form(buffer, i)
    } else {
        parse_absolute_form(buffer, i, b"/")
    };
    match url {
        Ok((_, url)) => Some(url),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h1::{parser::scanner::tests::expects_vector_scan, vector_blocks};
    use std::str::from_utf8_unchecked;

    fn test_url(method: &str, url: &str, expect: (&str, &str)) {
        println!("{method} {url} HTTP/1.1");
        let result = parse_url(url.as_bytes(), method.as_bytes(), url.as_bytes());
        assert!(result.is_some());
        let (authority, path) = result.unwrap();
        assert_eq!(
            (
                authority
                    .data_opt(url.as_bytes())
                    .map_or("", |data| unsafe { from_utf8_unchecked(data) }),
                path.data_opt(url.as_bytes())
                    .map_or("", |data| unsafe { from_utf8_unchecked(data) })
            ),
            expect
        );
    }

    /// With SSE4.2 or NEON a class of characters is scanned 16 bytes at a time, by
    /// its ranges, and byte by byte in its table without. Both scans stop at the same
    /// byte, whichever it is and wherever it stands, or at the end of the input,
    /// even one that is empty and points nowhere.
    ///
    /// TO SEE THIS RED: in `make_char_lookup` (`crates/kawa/src/protocol/utils.rs`),
    /// leave a range out of `len`, then run this test with the `simd` feature.
    #[test]
    fn both_scans_of_a_class_stop_at_the_same_byte() {
        let blocks = vector_blocks();
        type Scan = fn(&[u8]) -> IResult<&[u8], &[u8]>;
        macro_rules! scans {
            ($($class:ident)*) => {
                [$(
                    (stringify!($class), $class::take_while_fast as Scan, $class::take_while as Scan),
                    (stringify!($class), $class::take_while_complete_fast, $class::take_while_complete),
                )*]
            };
        }
        let scans = scans![tchar name_char vchar ck_char cv_char achar];
        // Up to three steps of 16 bytes, and what is left of each.
        for len in 0..=48 {
            let mut input = vec![b'a'; len];
            for (name, fast, table) in scans {
                assert_eq!(fast(&input), table(&input), "{name}: {len} times `a`");
            }
            for at in 0..len {
                for byte in 0..=u8::MAX {
                    input[at] = byte;
                    for (name, fast, table) in scans {
                        assert_eq!(
                            fast(&input),
                            table(&input),
                            "{name}: byte {byte:#04x} at {at} of {len}"
                        );
                    }
                }
                input[at] = b'a';
            }
        }
        assert_eq!(vector_blocks() > blocks, expects_vector_scan());
    }

    /// Two things that [`super::super::parse`] never asks for, but another caller
    /// may: it refuses an empty target before it reads it, and it reads the line
    /// end of a chunk apart from the size of the next one.
    #[test]
    fn an_empty_target_and_a_chunk_behind_another() {
        for method in ["GET", "OPTIONS", "CONNECT"] {
            test_url(method, "", ("", "/"));
        }
        let read = (&b"rest"[..], (&b"1a"[..], 26));
        assert_eq!(parse_chunk_header(true, b"1a\r\nrest"), Ok(read));
        assert_eq!(parse_chunk_header(false, b"\r\n1a\r\nrest"), Ok(read));
        assert!(parse_chunk_header(true, b"\r\n1a\r\nrest").is_err());
        assert!(parse_chunk_header(false, b"1a\r\nrest").is_err());
    }

    #[test]
    fn test_asterisk_form() {
        // server-wide:
        test_url("OPTIONS", "*", ("", "*"));
        // origin
        test_url("OPTIONS", "/index.html?k=v#h", ("", "/index.html?k=v#h"));
        // absolute + empty path
        test_url(
            "OPTIONS",
            "http://www.example.org:8001",
            ("www.example.org:8001", "*"),
        );
        // absolute + path
        test_url(
            "OPTIONS",
            "http://www.example.org:8001/index.html?k=v#h",
            ("www.example.org:8001", "/index.html?k=v#h"),
        );
    }

    #[test]
    fn test_authority_form() {
        // connect
        test_url(
            "CONNECT",
            "www.example.org:8001",
            ("www.example.org:8001", "/"),
        );
    }

    #[test]
    fn test_origin_form() {
        test_url("GET", "/index.html?k=v#h", ("", "/index.html?k=v#h"));
        test_url("OPTIONS", "/index.html?k=v#h", ("", "/index.html?k=v#h"));
    }

    #[test]
    fn test_absolute_form() {
        // empty path
        test_url(
            "GET",
            "http://www.example.org:8001",
            ("www.example.org:8001", "/"),
        );
        // empty path + query params
        test_url(
            "GET",
            "http://www.example.org:8001?k=v#h",
            ("www.example.org:8001", "?k=v#h"),
        );
        // empty path + path
        test_url(
            "GET",
            "http://www.example.org:8001/index.html?k=v#h",
            ("www.example.org:8001", "/index.html?k=v#h"),
        );
        // deprecated user-info + empty path + path
        test_url(
            "GET",
            "http://user:pass@www.example.org:8001/index.html?k=v#h",
            ("www.example.org:8001", "/index.html?k=v#h"),
        );
    }
}
