use crate::{Backend, Result, Transport, shared::SharedBackend};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
};

pub(crate) enum RunningBackend {
    Child(PipedBackend),
    Shared(SharedBackend),
}

impl RunningBackend {
    pub(crate) fn transport(&self) -> Transport {
        match self {
            Self::Child(_) => Transport::Stdio,
            Self::Shared(_) => Transport::Shared,
        }
    }

    pub(crate) fn send(&mut self, frame: &[u8]) -> Result<()> {
        match self {
            Self::Child(backend) => backend.send(frame),
            Self::Shared(backend) => Ok(backend.send(frame)?),
        }
    }

    pub(crate) fn close_input(&mut self) {
        match self {
            Self::Child(backend) => backend.close_input(),
            Self::Shared(backend) => backend.close_input(),
        }
    }

    pub(crate) fn stop(&mut self) {
        match self {
            Self::Child(backend) => backend.stop(),
            Self::Shared(backend) => backend.stop(),
        }
    }

    pub(crate) fn stop_child_after_write_failure(&mut self) -> bool {
        match self {
            Self::Child(backend) => {
                matches!(backend.child.try_wait(), Ok(None)) && backend.child.kill().is_ok()
            }
            Self::Shared(_) => false,
        }
    }

    pub(crate) fn finish_child(&mut self) -> Option<ExitStatus> {
        let Self::Child(backend) = self else {
            return None;
        };
        backend.child.try_wait().ok().flatten().or_else(|| {
            let _ = backend.child.kill();
            backend.child.wait().ok()
        })
    }
}

pub(crate) struct PipedBackend {
    child: Child,
    input: Option<ChildStdin>,
}

impl Drop for PipedBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

impl PipedBackend {
    pub(crate) fn start(spec: &Backend) -> Result<(Self, BufReader<ChildStdout>)> {
        let mut child = Command::new(&spec.program)
            .args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let input = child.stdin.take().ok_or("backend stdin was not piped")?;
        let output = child.stdout.take().ok_or("backend stdout was not piped")?;
        Ok((
            Self {
                child,
                input: Some(input),
            },
            BufReader::new(output),
        ))
    }

    fn send(&mut self, frame: &[u8]) -> Result<()> {
        let input = self.input.as_mut().ok_or("backend stdin is closed")?;
        input.write_all(frame)?;
        input.flush()?;
        Ok(())
    }

    fn close_input(&mut self) {
        self.input.take();
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn read_frame(reader: &mut impl BufRead) -> std::io::Result<Option<Vec<u8>>> {
    let mut frame = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok((!frame.is_empty()).then_some(frame));
        }
        let count = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |position| position + 1);
        frame.extend_from_slice(&available[..count]);
        reader.consume(count);
        if frame.len() > crate::MAX_FRAME_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "MCP frame exceeds 8 MiB",
            ));
        }
        if frame.last() == Some(&b'\n') {
            return Ok(Some(frame));
        }
    }
}
