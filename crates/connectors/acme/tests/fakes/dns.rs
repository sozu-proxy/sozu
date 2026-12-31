//! A name server that takes the updates of RFC 2136 for one zone, signed with one TSIG key.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard},
    time::SystemTime,
};

use hickory_proto::{
    dnssec::DnsSecError,
    op::{Message, MessageType, OpCode, ResponseCode},
    rr::{
        DNSClass, Name, RData, TSigResponseContext, TSigner,
        rdata::tsig::{TsigAlgorithm, TsigError},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

pub const ZONE: &str = "example.com";
pub const KEY_NAME: &str = "sozu-acme";
/// The secret of the TSIG key.
pub const SECRET: &[u8] = b"FAKE-S3CRET-of-the-TSIG-key-3141";

/// The name of a record, and its value.
pub type Txt = (String, String);

/// What is wrong with the signature of an answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Forgery {
    /// It is one hour old
    Old,
    /// It is the one of another key
    OtherKey,
    /// There is none
    Unsigned,
}

#[derive(Default)]
pub struct Zone {
    /// The TXT records of the zone
    pub records: Vec<Txt>,
    /// Every record that was added, removed or not since
    pub added: Vec<Txt>,
    /// Every removal, of a record that was there or not
    pub removed: Vec<Txt>,
    /// Whether to accept the updates and do nothing
    pub is_idle: bool,
    /// Whether an answer looks like one that someone else wrote
    pub forgery: Option<Forgery>,
}

pub struct Dns {
    pub address: SocketAddr,
    zone: Arc<Mutex<Zone>>,
}

impl Dns {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let dns = Self {
            address: listener.local_addr().expect("an address"),
            zone: Arc::default(),
        };
        let zone = dns.zone.to_owned();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                serve(stream, &zone).await;
            }
        });
        dns
    }

    pub fn zone(&self) -> MutexGuard<'_, Zone> {
        self.zone.lock().expect("the zone")
    }

    /// The same zone, for the ACME server to read.
    pub fn view(&self) -> Arc<Mutex<Zone>> {
        self.zone.to_owned()
    }
}

/// Answer one update.
async fn serve(mut stream: TcpStream, zone: &Mutex<Zone>) {
    let length = stream.read_u16().await.expect("the length of the update");
    let mut query = vec![0; length.into()];
    stream.read_exact(&mut query).await.expect("the update");

    let answer = answer(&query, zone);
    let length = u16::try_from(answer.len()).expect("a length");
    stream.write_u16(length).await.expect("to answer");
    stream.write_all(&answer).await.expect("to answer");
}

fn answer(query: &[u8], zone: &Mutex<Zone>) -> Vec<u8> {
    let update = Message::from_vec(query).expect("a message");
    let id = update.metadata.id;
    let now = SystemTime::UNIX_EPOCH.elapsed().expect("a time").as_secs();
    let name = Name::from_ascii(format!("{KEY_NAME}.")).expect("a name");
    let key = |secret: &[u8]| {
        TSigner::new(
            secret.to_vec(),
            TsigAlgorithm::HmacSha256,
            name.to_owned(),
            300,
        )
        .expect("a key")
    };
    let signer = key(SECRET);
    let forgery = zone.lock().expect("the zone").forgery;

    // RFC 8945 section 5.2.
    let (code, context) = match signer.verify_message_byte(query, None, true) {
        Ok((mac, _, times)) if times.contains(&now) => {
            let mut zone = zone.lock().expect("the zone");
            let code = apply(&update, &mut zone);
            let (time, signer) = match forgery {
                Some(Forgery::Old) => (now - 3600, signer),
                Some(Forgery::OtherKey) => (now, key(b"what the attacker has")),
                _ => (now, signer),
            };
            let context = TSigResponseContext::new(id, time, signer, mac, None);
            (code, context)
        }
        Ok((mac, ..)) => {
            let error = Some(TsigError::BadTime);
            let context = TSigResponseContext::new(id, now, signer, mac, error);
            (ResponseCode::NotAuth, context)
        }
        Err(DnsSecError::TsigWrongKey) => {
            let name = update.signature().expect("a signature").name.to_owned();
            let context = TSigResponseContext::unknown_key(id, now, name);
            (ResponseCode::NotAuth, context)
        }
        Err(_) => (
            ResponseCode::NotAuth,
            TSigResponseContext::bad_signature(id, now, signer),
        ),
    };

    let mut answer = Message::new(id, MessageType::Response, OpCode::Update);
    answer.metadata.response_code = code;
    let bytes = answer.to_vec().expect("an answer");
    if forgery == Some(Forgery::Unsigned) {
        return bytes;
    }
    answer.set_signature(context.sign(&bytes).expect("a signature"));
    answer.to_vec().expect("an answer")
}

/// RFC 2136 section 3.4.
fn apply(update: &Message, zone: &mut Zone) -> ResponseCode {
    assert_eq!(update.metadata.op_code, OpCode::Update);
    let of_the_update = update.queries[0].name().to_ascii();
    if of_the_update != format!("{ZONE}.") {
        return ResponseCode::NotAuth;
    }

    // The prerequisites of the update.
    assert_eq!(update.answers, []);
    for record in &update.authorities {
        let name = record.name.to_ascii();
        let name = name.trim_end_matches('.').to_owned();
        if !name.ends_with(&format!(".{ZONE}")) {
            return ResponseCode::NotZone;
        }
        let RData::TXT(txt) = &record.data else {
            return ResponseCode::Refused;
        };
        let txt = (name, txt.to_string());
        let is_idle = zone.is_idle;
        match record.dns_class {
            DNSClass::IN => {
                assert!(record.ttl <= 60, "a resolver would keep it");
                zone.added.push(txt.to_owned());
                if !is_idle && !zone.records.contains(&txt) {
                    zone.records.push(txt);
                }
            }
            DNSClass::NONE => {
                zone.records.retain(|record| *record != txt);
                zone.removed.push(txt);
            }
            class => panic!("an update of the class {class}, which other records would follow"),
        }
    }
    ResponseCode::NoError
}
