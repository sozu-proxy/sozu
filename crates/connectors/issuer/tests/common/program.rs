//! The standalone binary, as somebody types its commands.

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
};

use tempfile::TempDir;

const PROGRAM: &str = env!("CARGO_BIN_EXE_sozu-connector-issuer");

pub struct Program {
    pub directory: TempDir,
}

/// What a command said.
#[derive(Debug)]
pub struct Said {
    pub code: Option<i32>,
    pub output: String,
    pub error: String,
}

impl Said {
    pub fn json(&self) -> serde_json::Value {
        let json = serde_json::from_str(&self.output);
        json.unwrap_or_else(|error| panic!("{error}: {self:?}"))
    }
}

impl From<Output> for Said {
    fn from(output: Output) -> Self {
        let text = |bytes| String::from_utf8(bytes).expect("text");
        Self {
            code: output.status.code(),
            output: text(output.stdout),
            error: text(output.stderr),
        }
    }
}

impl Program {
    /// An issuer with an instance `lb-03` and a client `ci`, whose requests are `machine.csr`.
    pub fn new() -> Self {
        let directory = tempfile::tempdir().expect("a directory");
        let (_, request) = super::certificate_request(&["lb-03.example.com"]);
        fs::write(directory.path().join("machine.csr"), request).expect("the request");
        let program = Self { directory };
        program.good("init --lb-cluster jardin --address admin.example.com");
        program.good(
            "member-certificate --member lb-03 --request machine.csr --address lb-03.example.com \
             --out lb-03",
        );
        program.good("client-certificate --client ci --request machine.csr --out ci");
        program
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    pub fn read(&self, name: impl AsRef<Path>) -> String {
        let path = self.directory.path().join(name);
        fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    /// Runs `<line>`, and answers `input` when it asks.
    pub fn answer(&self, line: &str, input: &str) -> Said {
        self.start(Command::new(PROGRAM), line, input)
    }

    /// Runs a command that cannot write a file past `blocks` of 512 bytes, as on a full disk.
    pub fn short_of_disk(&self, blocks: usize, line: &str) -> Said {
        let mut shell = Command::new("sh");
        // Without the trap, the signal of this limit stops the program.
        let script = format!("trap '' XFSZ; ulimit -f {blocks}; exec \"$@\"");
        shell.args(["-c", &script, "sh", PROGRAM]);
        self.start(shell, line, "")
    }

    /// Runs a command that asks, and calls `meanwhile` once it has shown what it will do. Then it
    /// gets its `yes`.
    pub fn answer_late(&self, line: &str, meanwhile: impl FnOnce()) -> Said {
        let mut child = self.spawn(Command::new(PROGRAM), line);
        let mut question = [0];
        let mut error = String::new();
        let stderr = child.stderr.as_mut().expect("its errors");
        while !error.ends_with("[yes/no] ") {
            stderr.read_exact(&mut question).expect("a question");
            error.push(char::from(question[0]));
        }
        meanwhile();
        let mut stdin = child.stdin.take().expect("its input");
        stdin.write_all(b"yes\n").expect("the answer");
        drop(stdin);
        child.wait_with_output().expect("its end").into()
    }

    fn start(&self, command: Command, line: &str, input: &str) -> Said {
        let mut child = self.spawn(command, line);
        let mut stdin = child.stdin.take().expect("its input");
        // A command that asks nothing can end before it reads.
        let _ = stdin.write_all(input.as_bytes());
        drop(stdin);
        child.wait_with_output().expect("its end").into()
    }

    fn spawn(&self, mut command: Command, line: &str) -> Child {
        command
            .args(["--state", "state"])
            .args(line.split_whitespace())
            .current_dir(self.directory.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("to run the issuer")
    }

    pub fn run(&self, line: &str) -> Said {
        self.answer(line, "")
    }

    /// Runs a command that has to succeed.
    pub fn good(&self, line: &str) -> Said {
        let said = self.run(line);
        assert_eq!(said.code, Some(0), "{line}: {said:?}");
        said
    }

    /// Runs a command that has to succeed, whose first `words` can hold a blank.
    pub fn good_with(&self, words: &[&str], line: &str) -> Said {
        let mut command = Command::new(PROGRAM);
        command.args(words);
        let said = self.start(command, line, "");
        assert_eq!(said.code, Some(0), "{words:?} {line}: {said:?}");
        said
    }

    /// Runs a command that has to fail, and gives its error.
    pub fn bad(&self, line: &str) -> String {
        let said = self.run(line);
        assert!(matches!(said.code, Some(1 | 2)), "{line}: {said:?}");
        said.error
    }
}
