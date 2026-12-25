//! The records of a saved state, read one after the other.

use std::io::{BufRead, Read};

use sozu_command_lib::{parser::parse_one_request, proto::command::WorkerRequest};

/// The next order of a saved state, or `None` at its end.
///
/// A record is the JSON of one order and a NUL, as `ConfigState::write_requests_to_file`
/// (`crates/command/src/state.rs`) writes it. `record` holds its bytes. A record of more than
/// `longest` bytes is refused before the rest of it is read: a client may name a file of its own.
pub(super) fn next_saved_order(
    file: &mut impl BufRead,
    longest: u64,
    record: &mut Vec<u8>,
) -> Result<Option<WorkerRequest>, String> {
    record.clear();
    let read = Read::take(file, longest.saturating_add(1)).read_until(0, record);
    match read.map_err(|error| format!("Error reading the saved state file: {error}"))? {
        0 => return Ok(None),
        _ if record.pop_if(|byte| *byte == 0).is_some() => {}
        read if read as u64 > longest => {
            return Err(format!(
                "A record of the saved state is longer than {longest} bytes"
            ));
        }
        _ => return Err(UNREADABLE.to_owned()),
    }
    match parse_one_request(record) {
        Ok(order) => Ok(Some(order)),
        // Without the error of the parser, which quotes the record: it may hold a private key.
        Err(_) => Err(UNREADABLE.to_owned()),
    }
}

const UNREADABLE: &str = "Error consuming load state message";

#[cfg(test)]
mod tests {
    use std::io::BufReader;

    use sozu_command_lib::proto::command::request::RequestType;

    use super::*;

    /// The ids of the orders of `file`, read `size` bytes at a time, and how it ends.
    fn read_all(file: &str, longest: u64, size: usize) -> (Vec<String>, Result<(), String>) {
        let mut file = BufReader::with_capacity(size, file.as_bytes());
        let (mut record, mut ids) = (Vec::new(), Vec::new());
        loop {
            match next_saved_order(&mut file, longest, &mut record) {
                Ok(Some(order)) => ids.push(order.id),
                Ok(None) => return (ids, Ok(())),
                Err(message) => return (ids, Err(message)),
            }
        }
    }

    /// One record, with an id of `length` characters.
    fn record(length: usize) -> String {
        let order = RequestType::RemoveCluster("gone".to_owned());
        let order = WorkerRequest::new("x".repeat(length), order.into());
        let json = serde_json::to_string(&order).expect("the JSON of an order");
        format!("{json}\n\0")
    }

    #[test]
    fn every_order_is_read_whatever_the_size_of_the_reads() {
        let lengths = [3, 200, 1, 90];
        let file = lengths.map(record).concat();
        for size in 1..=file.len() {
            let (ids, end) = read_all(&file, 300, size);
            assert_eq!(ids.iter().map(String::len).collect::<Vec<_>>(), lengths);
            assert_eq!(end, Ok(()));
        }
    }

    #[test]
    fn a_record_longer_than_the_limit_ends_the_load() {
        let file = [record(1), record(9)].concat();
        let longest = record(9).len() as u64 - 1;
        assert_eq!(read_all(&file, longest, 64).1, Ok(()));
        let (ids, end) = read_all(&file, longest - 1, 64);
        assert_eq!(ids, ["x"]);
        let limit = longest - 1;
        let message = format!("A record of the saved state is longer than {limit} bytes");
        assert_eq!(end, Err(message));
    }

    /// What was read before still counts. The message says nothing of the record: it may
    /// hold the private key of a certificate.
    #[test]
    fn a_damaged_record_ends_the_load() {
        let cut = record(1);
        for damaged in [
            "\0",
            "\n",
            "\n\0",
            "{\"id\":\"secret\"\0",
            cut.trim_end_matches('\0'),
        ] {
            let (ids, end) = read_all(&[&record(1), damaged].concat(), 300, 64);
            assert_eq!(ids, ["x"], "{damaged:?}");
            assert_eq!(end, Err(UNREADABLE.to_owned()), "{damaged:?}");
        }
    }
}
