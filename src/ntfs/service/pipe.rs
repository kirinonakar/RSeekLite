use std::{
    io::{self, Write},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, HANDLE, WAIT_TIMEOUT,
    },
    Storage::FileSystem::{ReadFile, WriteFile},
    System::{
        IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED},
        Pipes::{ConnectNamedPipe, DisconnectNamedPipe},
        Threading::{CreateEventW, INFINITE},
    },
};

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct ServerPipe {
    handle: OwnedHandle,
    event: OwnedHandle,
    write_failed: bool,
}

impl ServerPipe {
    pub(super) fn new(handle: OwnedHandle) -> io::Result<Self> {
        let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle,
            event: unsafe { OwnedHandle::from_raw_handle(event) },
            write_failed: false,
        })
    }

    pub(super) fn connect(&mut self) -> io::Result<()> {
        self.write_failed = false;
        match self.transfer(INFINITE, |pipe, state| unsafe {
            ConnectNamedPipe(pipe, state)
        }) {
            Ok(_) => Ok(()),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub(super) fn read_request(&mut self, timeout: Duration) -> io::Result<[u8; 30]> {
        let deadline = Instant::now() + timeout;
        let mut request = [0; 30];
        let mut remaining = &mut request[..];
        while !remaining.is_empty() {
            let time_left = deadline.saturating_duration_since(Instant::now());
            if time_left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let n = self.read_for(remaining, time_left)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            remaining = &mut remaining[n..];
        }
        Ok(request)
    }

    pub(super) fn finish_response(&mut self) {
        // The protocol has its own response terminator. The client closes its
        // end after consuming it. Bound the wait for that close so disconnecting
        // cannot discard a normally delivered response.
        let _ = self.read_for(&mut [0], RESPONSE_TIMEOUT);
    }

    pub(super) fn disconnect(&mut self) {
        unsafe { DisconnectNamedPipe(self.as_raw_handle()) };
    }

    fn read_for(&mut self, data: &mut [u8], timeout: Duration) -> io::Result<usize> {
        self.transfer(wait_ms(timeout), |pipe, state| unsafe {
            ReadFile(
                pipe,
                data.as_mut_ptr(),
                data.len().min(u32::MAX as usize) as u32,
                ptr::null_mut(),
                state,
            )
        })
    }

    fn write_for(&mut self, data: &[u8], timeout: Duration) -> io::Result<usize> {
        self.transfer(wait_ms(timeout), |pipe, state| unsafe {
            WriteFile(
                pipe,
                data.as_ptr(),
                data.len().min(u32::MAX as usize) as u32,
                ptr::null_mut(),
                state,
            )
        })
    }

    fn transfer(
        &mut self,
        timeout: u32,
        begin: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32,
    ) -> io::Result<usize> {
        let pipe = self.as_raw_handle();
        let mut state = OVERLAPPED {
            hEvent: self.event.as_raw_handle(),
            ..Default::default()
        };
        let state = &raw mut state;
        if begin(pipe, state) == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(error);
            }
        }
        let mut bytes = 0;
        if unsafe { GetOverlappedResultEx(pipe, state, &mut bytes, timeout, 0) } != 0 {
            return Ok(bytes as usize);
        }
        let error = io::Error::last_os_error();
        if error
            .raw_os_error()
            .is_some_and(|code| code == WAIT_TIMEOUT as i32 || code == ERROR_IO_INCOMPLETE as i32)
        {
            // Cancellation is asynchronous. Keep the event, state and caller's
            // buffer alive until the kernel reports completion.
            unsafe {
                CancelIoEx(pipe, state);
                GetOverlappedResult(pipe, state, &mut bytes, 1);
            }
            return Err(io::ErrorKind::TimedOut.into());
        }
        Err(error)
    }
}

fn wait_ms(timeout: Duration) -> u32 {
    timeout.as_millis().clamp(1, (INFINITE - 1) as u128) as u32
}

impl AsRawHandle for ServerPipe {
    fn as_raw_handle(&self) -> HANDLE {
        self.handle.as_raw_handle()
    }
}

impl Write for ServerPipe {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        // BufWriter may try to flush again on drop after a failed write.
        if self.write_failed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if data.is_empty() {
            return Ok(0);
        }
        let result = self.write_for(data, RESPONSE_TIMEOUT).and_then(|n| {
            if n == 0 {
                Err(io::ErrorKind::WriteZero.into())
            } else {
                Ok(n)
            }
        });
        self.write_failed = result.is_err();
        result
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Read,
        sync::atomic::{AtomicU32, Ordering},
    };

    fn private_pipe() -> (String, ServerPipe) {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let address = format!(
            r"\\.\pipe\RSeekLite.test.{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        );
        let server = super::super::server_pipe_at(true, &address).unwrap();
        (address, server)
    }

    #[test]
    fn delivers_a_buffered_reply_before_reusing_the_pipe() {
        let (address, mut server) = private_pipe();
        for marker in [42, 71] {
            let address = address.clone();
            let client = std::thread::spawn(move || {
                let mut pipe = super::super::connect(&address, std::process::id()).unwrap();
                pipe.write_all(&[marker; 30]).unwrap();
                let mut reply = vec![0; 128 * 1024];
                pipe.read_exact(&mut reply).unwrap();
                assert!(reply.iter().all(|&byte| byte == marker));
            });
            server.connect().unwrap();
            assert_eq!(
                server.read_request(Duration::from_secs(2)).unwrap(),
                [marker; 30]
            );
            server.write_all(&vec![marker; 128 * 1024]).unwrap();
            server.finish_response();
            server.disconnect();
            client.join().unwrap();
        }
    }

    #[test]
    fn cancels_a_pending_transfer_at_the_deadline() {
        let (address, mut server) = private_pipe();
        let mut client = super::super::connect(&address, std::process::id()).unwrap();
        server.connect().unwrap();
        let timeout = Duration::from_millis(50);
        assert_eq!(
            server.read_request(timeout).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        // Cancellation completes before the server reuses the event and buffer.
        client.write_all(&[42; 30]).unwrap();
        assert_eq!(
            server.read_request(Duration::from_secs(2)).unwrap(),
            [42; 30]
        );
        let data = vec![0; 128 * 1024];
        assert_eq!(
            server.write_for(&data, timeout).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        server.disconnect();
    }
}
