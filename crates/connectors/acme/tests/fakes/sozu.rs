//! The command socket of a Sōzu, which applies each request to a [`ConfigState`]: it
//! accepts and refuses what the main process of the real one does.

use std::{
    fs,
    net::Shutdown,
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    thread,
};

use sozu_command_lib::{
    certificate::Fingerprint,
    channel::Channel,
    proto::command::{Request, Response, ResponseStatus, request::RequestType},
    state::ConfigState,
};

/// One run of Sōzu, from its start to its stop.
#[derive(Default)]
pub struct Run {
    pub state: ConfigState,
    pub accepted: Vec<RequestType>,
    pub refused: Vec<RequestType>,
    /// The only certificates that it takes, when it does not take them all
    pub takes_only: Option<Vec<Fingerprint>>,
    connections: Vec<UnixStream>,
    is_stopped: bool,
}

impl Run {
    fn answer(&mut self, request: Request) -> Response {
        let is_accepted = self.takes(&request) && self.state.dispatch(&request).is_ok();
        let request = request.request_type.expect("a request");
        let status = if is_accepted {
            self.accepted.push(request);
            ResponseStatus::Ok
        } else {
            self.refused.push(request);
            ResponseStatus::Failure
        };
        Response {
            status: status as i32,
            ..Response::default()
        }
    }

    fn takes(&self, request: &Request) -> bool {
        let certificate = match &request.request_type {
            Some(RequestType::AddCertificate(add)) => &add.certificate,
            Some(RequestType::ReplaceCertificate(replace)) => &replace.new_certificate,
            _ => return true,
        };
        let fingerprint = certificate.fingerprint().expect("a certificate");
        self.takes_only
            .as_ref()
            .is_none_or(|taken| taken.contains(&fingerprint))
    }

    /// The fingerprints of the certificates that Sōzu holds.
    pub fn held(&self) -> Vec<Fingerprint> {
        self.state
            .certificates
            .values()
            .flat_map(|certificates| certificates.keys().cloned())
            .collect()
    }
}

pub struct Sozu {
    pub configuration: PathBuf,
    socket: PathBuf,
    run: Arc<Mutex<Run>>,
}

impl Sozu {
    pub fn start(directory: &Path) -> Self {
        let socket = directory.join("sozu.sock");
        let configuration = directory.join("sozu.toml");
        let content = "command_socket = \"./sozu.sock\"\nmax_connections = 10\n";
        fs::write(&configuration, content).expect("to write the configuration of Sōzu");
        Self {
            configuration,
            run: serve(&socket, Run::default()),
            socket,
        }
    }

    pub fn run(&self) -> MutexGuard<'_, Run> {
        self.run.lock().expect("the run of Sōzu")
    }

    /// Stop Sōzu, which closes its connections and its socket.
    pub fn stop(&self) {
        let mut run = self.run();
        run.is_stopped = true;
        for connection in run.connections.drain(..) {
            let _ = connection.shutdown(Shutdown::Both);
        }
        fs::remove_file(&self.socket).expect("to remove the socket");
    }

    /// Start another Sōzu in the place of the one that is stopped. It has no certificate,
    /// and takes the same ones.
    pub fn start_again(&mut self) {
        let takes_only = self.run().takes_only.to_owned();
        let run = Run {
            takes_only,
            ..Run::default()
        };
        self.run = serve(&self.socket, run);
    }

    pub fn restart(&mut self) {
        self.stop();
        self.start_again();
    }
}

fn serve(socket: &Path, run: Run) -> Arc<Mutex<Run>> {
    let listener = UnixListener::bind(socket).expect("to bind the command socket");
    let run = Arc::new(Mutex::new(run));
    let current = run.to_owned();
    thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            {
                let mut run = current.lock().expect("the run of Sōzu");
                if run.is_stopped {
                    return;
                }
                run.connections
                    .push(stream.try_clone().expect("to clone a connection"));
            }
            let current = current.to_owned();
            thread::spawn(move || {
                stream.set_nonblocking(true).expect("a non-blocking socket");
                let stream = mio::net::UnixStream::from_std(stream);
                let mut channel = Channel::<Response, Request>::new(stream, 16_384, 163_840);
                channel.blocking().expect("a blocking channel");
                while let Ok(request) = channel.read_message() {
                    let answer = current.lock().expect("the run of Sōzu").answer(request);
                    if channel.write_message(&answer).is_err() {
                        return;
                    }
                }
            });
        }
    });
    run
}
