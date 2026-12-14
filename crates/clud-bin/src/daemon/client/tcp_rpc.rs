//! Deadline-bounded daemon request/response exchanges on the TCP wire.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::SocketAddr;

use crate::sync::{Deadline, DeadlineTcpStream};

use super::{encode_daemon_request_line, wire_error_to_io, DaemonRequest, DaemonWireFormat};

pub(super) fn exchange(
    address: &SocketAddr,
    request: &DaemonRequest,
    format: DaemonWireFormat,
    deadline: Deadline,
    response_limit: Option<u64>,
) -> io::Result<String> {
    let bytes = encode_daemon_request_line(request, format).map_err(wire_error_to_io)?;
    let mut stream = DeadlineTcpStream::connect(address, deadline)?;
    stream.write_all(&bytes)?;
    stream.flush()?;
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    if let Some(limit) = response_limit {
        // Read one byte past the cap so a truncated reply is an error.
        let count = reader.take(limit + 1).read_line(&mut line)?;
        if count as u64 > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "daemon response exceeds the size limit",
            ));
        }
    } else {
        reader.read_line(&mut line)?;
    }
    Ok(line)
}

pub(in crate::daemon) fn json_line_exchange<Request, Response>(
    address: &SocketAddr,
    request: &Request,
    deadline: Deadline,
) -> io::Result<(DeadlineTcpStream, Response)>
where
    Request: serde::Serialize,
    Response: serde::de::DeserializeOwned,
{
    let mut stream = DeadlineTcpStream::connect(address, deadline)?;
    serde_json::to_writer(&mut stream, request)?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    let mut line = String::new();
    if BufReader::new(&mut stream).read_line(&mut line)? == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let reply = serde_json::from_str(&line)?;
    Ok((stream, reply))
}
