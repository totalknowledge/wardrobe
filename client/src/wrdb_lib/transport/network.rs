use crate::wrdb_lib::command::ClientTlsConfig;
use crate::wrdb_lib::protocol::{ProtocolFrame, ProtocolOpcode};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde_json::Value;
use std::fs;
use std::io::{BufReader, Error, ErrorKind, Read, Result, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

pub struct NetworkTransport {
    host: String,
    port: u16,
    stream: Mutex<NetworkStream>,
}

enum NetworkStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl NetworkTransport {
    pub fn connect(host: String, port: u16, tls: Option<&ClientTlsConfig>) -> Result<Self> {
        Self::connect_with_server_name(host, port, tls, None)
    }

    pub(crate) fn connect_with_server_name(
        host: String,
        port: u16,
        tls: Option<&ClientTlsConfig>,
        server_name: Option<&str>,
    ) -> Result<Self> {
        Self::connect_with_timeouts(
            host,
            port,
            tls,
            server_name,
            Duration::from_secs(10),
            Duration::from_secs(30),
        )
    }

    pub(crate) fn connect_with_timeouts(
        host: String,
        port: u16,
        tls: Option<&ClientTlsConfig>,
        server_name: Option<&str>,
        connect_timeout: Duration,
        io_timeout: Duration,
    ) -> Result<Self> {
        let stream = connect_tcp(&host, port, connect_timeout)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(io_timeout))?;
        stream.set_write_timeout(Some(io_timeout))?;
        let stream = match tls {
            Some(tls) => NetworkStream::Tls(Box::new(connect_tls(
                stream,
                tls,
                server_name.unwrap_or("localhost"),
            )?)),
            None => NetworkStream::Plain(stream),
        };
        Ok(Self {
            host,
            port,
            stream: Mutex::new(stream),
        })
    }

    pub fn execute(&self, command: &Value) -> Result<Value> {
        let payload = serde_json::to_vec(command).map_err(|error| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("Failed to serialize Wardrobe command: {error}"),
            )
        })?;

        let mut stream = self.stream.lock().map_err(|_| {
            Error::other(format!(
                "Wardrobe protocol stream lock was poisoned for {}:{}",
                self.host, self.port
            ))
        })?;

        let mut transmitted = false;
        let result = (|| {
            ProtocolFrame::write_payload_to_stream_unflushed(
                ProtocolOpcode::Command,
                &payload,
                &mut *stream,
            )?;
            transmitted = true;
            let response = ProtocolFrame::read_from_stream(&mut *stream)?;

            match response.opcode {
                ProtocolOpcode::Result => {
                    serde_json::from_slice(&response.payload).map_err(|error| {
                        Error::new(
                            ErrorKind::InvalidData,
                            format!("Failed to deserialize Wardrobe command result: {error}"),
                        )
                    })
                }
                ProtocolOpcode::Error => Err(Error::new(
                    ErrorKind::Other,
                    String::from_utf8_lossy(&response.payload).into_owned(),
                )),
                ProtocolOpcode::Command => Err(Error::new(
                    ErrorKind::InvalidData,
                    "Wardrobe server returned a command frame where a result was expected",
                )),
            }
        })();

        match result {
            Ok(value) => Ok(value),
            Err(error)
                if transmitted
                    && crate::wrdb_lib::transport::pool::is_transport_failure(&error) =>
            {
                Err(crate::wrdb_lib::transport::pool::ambiguous_outcome_error(
                    error,
                ))
            }
            Err(error) => Err(error),
        }
    }
}

fn connect_tcp(host: &str, port: u16, timeout: Duration) -> Result<TcpStream> {
    let mut last_error = Error::new(
        ErrorKind::InvalidInput,
        format!("Wardrobe network target {host}:{port} did not resolve to an address"),
    );
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

impl Read for NetworkStream {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buffer),
            Self::Tls(stream) => stream.read(buffer),
        }
    }
}

impl Write for NetworkStream {
    fn write(&mut self, buffer: &[u8]) -> Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buffer),
            Self::Tls(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

fn connect_tls(
    mut stream: TcpStream,
    tls: &ClientTlsConfig,
    server_name: &str,
) -> Result<StreamOwned<ClientConnection, TcpStream>> {
    let mut roots = RootCertStore::empty();
    for certificate in load_certificates(&tls.ca_cert)? {
        roots.add(certificate).map_err(|error| {
            Error::new(
                ErrorKind::InvalidData,
                format!(
                    "Invalid trusted server CA certificate {}: {error}",
                    tls.ca_cert.display()
                ),
            )
        })?;
    }
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_client_auth_cert(
            load_certificates(&tls.client_cert)?,
            load_private_key(&tls.client_key)?,
        )
        .map_err(|error| {
            Error::new(
                ErrorKind::InvalidData,
                format!("Invalid client TLS identity: {error}"),
            )
        })?;
    let server_name = ServerName::try_from(server_name.to_owned()).map_err(|error| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Invalid TLS server name: {error}"),
        )
    })?;
    let mut connection = ClientConnection::new(std::sync::Arc::new(config), server_name)
        .map_err(tls_connection_error)?;
    while connection.is_handshaking() {
        connection.complete_io(&mut stream)?;
    }
    Ok(StreamOwned::new(connection, stream))
}

fn load_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let bytes = fs::read(path)?;
    let mut reader = BufReader::new(bytes.as_slice());
    let certificates = rustls_pemfile::certs(&mut reader).collect::<Result<Vec<_>>>()?;
    if certificates.is_empty() {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("No certificates found in {}", path.display()),
        ));
    }
    Ok(certificates)
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    let bytes = fs::read(path)?;
    rustls_pemfile::private_key(&mut BufReader::new(bytes.as_slice()))?.ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidData,
            format!("No private key found in {}", path.display()),
        )
    })
}

fn tls_connection_error(error: rustls::Error) -> Error {
    Error::new(
        ErrorKind::ConnectionRefused,
        format!("Failed to configure TLS connection: {error}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread::{self, JoinHandle};

    fn spawn_response(opcode: ProtocolOpcode, payload: Vec<u8>) -> (u16, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let frame = ProtocolFrame::read_from_stream(&mut stream).unwrap();
            assert_eq!(frame.opcode, ProtocolOpcode::Command);
            assert_eq!(
                serde_json::from_slice::<Value>(&frame.payload).unwrap(),
                serde_json::json!({"op": "ping"})
            );
            ProtocolFrame::new(opcode, payload)
                .write_to_stream(&mut stream)
                .unwrap();
        });
        (port, handle)
    }

    #[test]
    fn plain_transport_handles_result_and_protocol_errors() {
        let cases = [
            (ProtocolOpcode::Result, br#"{"status":"ok"}"#.to_vec(), None),
            (
                ProtocolOpcode::Error,
                b"server rejected command".to_vec(),
                Some(ErrorKind::Other),
            ),
            (
                ProtocolOpcode::Command,
                br#"{"unexpected":true}"#.to_vec(),
                Some(ErrorKind::InvalidData),
            ),
            (
                ProtocolOpcode::Result,
                b"invalid-json".to_vec(),
                Some(ErrorKind::InvalidData),
            ),
        ];

        for (opcode, payload, expected_error) in cases {
            let (port, handle) = spawn_response(opcode, payload);
            let transport = NetworkTransport::connect("127.0.0.1".to_string(), port, None).unwrap();
            let result = transport.execute(&serde_json::json!({"op": "ping"}));
            match expected_error {
                Some(kind) => assert_eq!(result.unwrap_err().kind(), kind),
                None => assert_eq!(result.unwrap()["status"], "ok"),
            }
            handle.join().unwrap();
        }
    }

    #[test]
    fn transport_and_tls_helpers_report_connection_and_file_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        assert!(NetworkTransport::connect("127.0.0.1".to_string(), port, None).is_err());

        let temp_dir = std::env::temp_dir();
        let suffix = uuid::Uuid::new_v4();
        let certificate_path = temp_dir.join(format!("wardrobe_empty_certificate_{suffix}.pem"));
        let key_path = temp_dir.join(format!("wardrobe_empty_key_{suffix}.pem"));
        fs::write(&certificate_path, []).unwrap();
        fs::write(&key_path, []).unwrap();

        assert_eq!(
            load_certificates(&certificate_path).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(
            load_private_key(&key_path).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert!(load_certificates(&temp_dir.join(format!("missing_{suffix}.pem"))).is_err());

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let _ = listener.accept().unwrap();
        });
        let tls = ClientTlsConfig::new(&certificate_path, &certificate_path, &key_path);
        assert_eq!(
            NetworkTransport::connect("127.0.0.1".to_string(), port, Some(&tls))
                .err()
                .map(|error| error.kind()),
            Some(ErrorKind::InvalidData)
        );
        handle.join().unwrap();

        assert_eq!(
            tls_connection_error(rustls::Error::General("test".to_string())).kind(),
            ErrorKind::ConnectionRefused
        );

        let _ = fs::remove_file(certificate_path);
        let _ = fs::remove_file(key_path);
    }
}
