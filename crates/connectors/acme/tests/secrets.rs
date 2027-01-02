//! No secret leaves the state directory, except the key of a certificate, which Sōzu
//! needs. This file captures the log of a whole process, hence its one test.

mod fakes;

use std::time::SystemTime;

use base64::{
    Engine,
    prelude::{BASE64_STANDARD, BASE64_URL_SAFE_NO_PAD},
};
use fakes::{Bench, acme::DAY, acme::problem, dns, log, until};

/// The forms in which `secret` could be written: its bytes, their base64 and what `Debug`
/// makes of a slice.
fn forms(secret: &[u8]) -> Vec<String> {
    let hexadecimal: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
    let list = format!("{secret:?}");
    let mut forms = vec![
        // The ends depend on what is beside.
        BASE64_STANDARD
            .encode(secret)
            .trim_end_matches('=')
            .to_owned(),
        BASE64_URL_SAFE_NO_PAD.encode(secret),
        hexadecimal,
        list.trim_matches(['[', ']']).to_owned(),
    ];
    forms.extend(str::from_utf8(secret).map(str::to_owned));
    forms
}

#[tokio::test]
async fn no_secret_is_in_the_log_nor_in_the_metrics() {
    log::capture();
    let mut bench = Bench::new().await;
    bench.certificates = vec![("site", vec!["www.example.com"])];
    let mut shown = vec![format!("{:?}", bench.config())];

    // A certificate, a renewal that the ACME server refuses, another that the name server
    // refuses, and a Sōzu that restarts.
    {
        let mut directory = bench.acme.directory();
        directory.lifetime = 90 * DAY;
        directory.age = 80 * DAY;
    }
    let connector = bench.start();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    bench.sozu.restart();
    until("certificate in Sōzu", || {
        !bench.sozu.run().held().is_empty()
    })
    .await;
    connector.stop().await;

    bench.acme.directory().refusal = Some(problem(403, "unauthorized", "no"));
    let connector = bench.start();
    until("refusal", || {
        log::lines_with(&["Could not obtain"]).len() == 1
    })
    .await;
    connector.stop().await;

    bench.acme.directory().refusal = None;
    bench.secret = b"another secret".to_vec();
    let connector = bench.start();
    until("refusal", || {
        log::lines_with(&["Could not obtain"]).len() == 2
    })
    .await;
    connector.stop().await;

    // The account that a wrong value makes unusable.
    let state = bench.state_directory();
    let account = fs_find(&state, "account.json");
    let text = std::fs::read_to_string(&account).expect("the account");
    let key = serde_json::from_str::<serde_json::Value>(&text).expect("JSON")["key_pkcs8"]
        .as_str()
        .expect("a key")
        .to_owned();
    std::fs::write(&account, text.replace("\"id\"", "\"id\": 1, \"other\"")).expect("to write");
    let connector = bench.start();
    until("refusal", || {
        log::lines_with(&["Could not obtain"]).len() == 3
    })
    .await;
    connector.stop().await;

    let store = bench.store();
    let certificate = store.accepted("site").expect("to read");
    let certificate = certificate.expect("a certificate");
    assert!(!certificate.validity.is_over(SystemTime::now()));
    shown.push(format!("{certificate:?}"));
    shown.push(format!("{:?}", bench.store()));
    shown.push(prometheus_text());
    let log = log::text();
    for span in ["hyper", "rustls", "sozu_acme_connector", "Could not obtain"] {
        assert!(log.contains(span), "the capture has the lines of {span}");
    }
    shown.push(log);

    let account_key = BASE64_URL_SAFE_NO_PAD.decode(&key).expect("base64url");
    // Without what every key of this type has: the header of PKCS#8.
    let account_scalar = &account_key[36..68];
    let pem = &certificate.material.key;
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("---"))
        .collect();
    let certificate_key = BASE64_STANDARD.decode(&body).expect("base64");
    let certificate_scalar = &certificate_key[36..68];

    let mut secrets = vec![key, body, "BEGIN PRIVATE KEY".to_owned()];
    for secret in [
        &account_key[..],
        account_scalar,
        &certificate_key[..],
        certificate_scalar,
        dns::SECRET,
        b"another secret",
    ] {
        secrets.extend(forms(secret));
    }
    for text in &shown {
        for secret in &secrets {
            if let Some(position) = text.find(secret.as_str()) {
                let around = text[..position].rfind('\n').map_or(0, |line| line + 1);
                panic!("a secret is in this line: {}", &text[around..position]);
            }
        }
    }

    // Sōzu receives the key of the certificate, and no other one.
    let state = format!("{:?}", bench.sozu.run().accepted);
    let sent = serde_json::to_string(&bench.sozu.run().state).expect("the state of Sōzu");
    for text in [state, sent] {
        for secret in [&account_key[..], account_scalar, dns::SECRET] {
            assert!(forms(secret).iter().all(|form| !text.contains(form)));
        }
    }
}

fn prometheus_text() -> String {
    let text = prometheus::TextEncoder::new()
        .encode_to_string(&prometheus::gather())
        .expect("the metrics");
    assert!(text.contains("proxy_manager_acme_orders"), "got {text}");
    text
}

fn fs_find(directory: &std::path::Path, name: &str) -> std::path::PathBuf {
    fakes::rights(directory)
        .into_iter()
        .map(|(path, _)| path)
        .find(|path| path.ends_with(name))
        .expect("the file")
}
