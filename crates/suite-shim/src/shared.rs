use std::{
    io::{self, BufReader, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
};

pub(crate) type Connector<'a> = dyn Fn() -> io::Result<UnixStream> + 'a;

pub(crate) struct SharedBackend(UnixStream);

impl SharedBackend {
    pub(crate) fn start(stream: UnixStream) -> io::Result<(Self, BufReader<UnixStream>)> {
        let reader = BufReader::new(stream.try_clone()?);
        Ok((Self(stream), reader))
    }

    pub(crate) fn send(&mut self, frame: &[u8]) -> io::Result<()> {
        self.0.write_all(frame)
    }

    pub(crate) fn close_input(&self) {
        let _ = self.0.shutdown(Shutdown::Write);
    }

    pub(crate) fn stop(&self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

impl Drop for SharedBackend {
    fn drop(&mut self) {
        self.stop();
    }
}
