use crate::{Backend, Result};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

pub struct RunningBackend {
    pub child: Child,
    input: Option<ChildStdin>,
}

impl Drop for RunningBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

impl RunningBackend {
    pub fn start(spec: &Backend) -> Result<(Self, BufReader<ChildStdout>)> {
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

    pub fn send(&mut self, frame: &[u8]) -> Result<()> {
        let input = self.input.as_mut().ok_or("backend stdin is closed")?;
        input.write_all(frame)?;
        input.flush()?;
        Ok(())
    }

    pub fn close_input(&mut self) {
        self.input.take();
    }

    pub fn stop(&mut self) {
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
