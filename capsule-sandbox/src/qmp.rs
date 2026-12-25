//! QEMU's control socket: enough of QMP to stop a machine, swap its disk for one that fails, and
//! wait for nothing.

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::error::{Context as _, Failure, Reason, Result};

/// One connection to one QEMU.
#[derive(Debug)]
pub struct Qmp {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Qmp {
    /// Connects and leaves the greeting state.
    pub fn connect(socket: &Path) -> Result<Self> {
        let writer = UnixStream::connect(socket)
            .map_err(|error| Failure::new(Reason::NotUp, format!("that guest is off: {error}")))?;
        writer
            .set_read_timeout(Some(Duration::from_secs(20)))
            .doing("setting a deadline on QEMU")?;
        let reader = BufReader::new(writer.try_clone().doing("connecting to QEMU")?);
        let mut qmp = Self { reader, writer };
        qmp.read()?;
        qmp.run("qmp_capabilities", json!({}))?;
        Ok(qmp)
    }

    fn read(&mut self) -> Result<Value> {
        let mut line = String::new();
        let read = self
            .reader
            .read_line(&mut line)
            .doing("reading from QEMU")?;
        if read == 0 {
            return Err(Failure::new(Reason::Internal, "QEMU closed the connection"));
        }
        serde_json::from_str(&line).doing("decoding QEMU's answer")
    }

    /// Runs one command and returns what it returned.
    pub fn run(&mut self, command: &str, arguments: Value) -> Result<Value> {
        let mut message = json!({ "execute": command });
        if arguments.as_object().is_some_and(|map| !map.is_empty()) {
            message["arguments"] = arguments;
        }
        writeln!(self.writer, "{message}").doing("writing to QEMU")?;
        loop {
            let mut answer = self.read()?;
            if let Some(error) = answer.get("error") {
                return Err(Failure::new(
                    Reason::FaultFailed,
                    format!("QEMU refused {command}: {}", error["desc"]),
                ));
            }
            // Events arrive between answers.
            if answer.get("return").is_some() {
                return Ok(answer["return"].take());
            }
        }
    }
}
