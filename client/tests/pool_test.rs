use serde_json::{Value, json};
use std::io::{ErrorKind, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use wardrobe_client::{
    ClientPoolConfig, Command, CommandResult, OperationFilter, OperationOptions, ProtocolFrame,
    ProtocolOpcode, WardrobeClient,
};

fn write_result(stream: &mut impl Write, result: CommandResult) {
    ProtocolFrame::new(ProtocolOpcode::Result, serde_json::to_vec(&result).unwrap())
        .write_to_stream(stream)
        .unwrap();
}

fn count_command() -> Command {
    Command::Count {
        filter: OperationFilter::drawer("books"),
        options: OperationOptions::default(),
    }
}

fn spawn_tcp_server(
    max_commands_per_connection: usize,
) -> (u16, Arc<AtomicUsize>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_clone = Arc::clone(&accepts);
    let handle = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let mut workers = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    accepts_clone.fetch_add(1, Ordering::SeqCst);
                    workers.push(thread::spawn(move || {
                        let mut stream = stream;
                        stream.set_nonblocking(false).ok();
                        for index in 0..max_commands_per_connection {
                            match ProtocolFrame::read_from_stream(&mut stream) {
                                Ok(frame) => {
                                    assert_eq!(frame.opcode, ProtocolOpcode::Command);
                                    write_result(&mut stream, CommandResult::Count(index + 1));
                                }
                                Err(_) => break,
                            }
                        }
                    }));
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    if workers.iter().all(|worker| worker.is_finished()) && !workers.is_empty() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        for worker in workers {
            let _ = worker.join();
        }
    });
    (port, accepts, handle)
}

#[test]
fn pool_config_defaults_preserve_single_connection_reuse() {
    let (port, accepts, handle) = spawn_tcp_server(8);
    let client = WardrobeClient::open(format!("wardrobe://127.0.0.1:{port}")).unwrap();
    assert_eq!(client.pool_config().max_connections, 1);
    for expected in 1..=4 {
        assert_eq!(
            client.execute_command(count_command()).unwrap(),
            CommandResult::Count(expected)
        );
    }
    assert_eq!(accepts.load(Ordering::SeqCst), 1);
    assert_eq!(client.connection_opens(), 1);
    drop(client);
    handle.join().unwrap();
}

#[test]
fn invalid_pool_config_is_rejected_before_connecting() {
    let invalid = ClientPoolConfig {
        max_connections: 0,
        acquisition_timeout: Duration::from_secs(1),
        connect_timeout: Duration::from_secs(1),
        io_timeout: Duration::from_secs(1),
    };
    match WardrobeClient::open_with_pool("wardrobe://127.0.0.1:1", invalid) {
        Ok(_) => panic!("invalid pool config should fail before connecting"),
        Err(error) => assert_eq!(error.kind(), ErrorKind::InvalidInput),
    }
}

#[test]
fn independent_clients_keep_separate_pool_configuration() {
    let first =
        ClientPoolConfig::new(2, Duration::from_millis(250), Duration::from_secs(2)).unwrap();
    let second = ClientPoolConfig::default();
    let (port, _, handle) = spawn_tcp_server(4);
    let client_a =
        WardrobeClient::open_with_pool(format!("wardrobe://127.0.0.1:{port}"), first.clone())
            .unwrap();
    let client_b = WardrobeClient::open(format!("wardrobe://127.0.0.1:{port}")).unwrap();
    assert_eq!(client_a.pool_config(), &first);
    assert_eq!(client_b.pool_config(), &second);
    drop(client_a);
    drop(client_b);
    handle.join().unwrap();
}

#[test]
fn independent_clients_do_not_share_pool_connections() {
    let (port, accepts, handle) = spawn_tcp_server(2);
    let first = WardrobeClient::open(format!("wardrobe://127.0.0.1:{port}")).unwrap();
    let second = WardrobeClient::open(format!("wardrobe://127.0.0.1:{port}")).unwrap();
    assert_eq!(
        first.execute_command(count_command()).unwrap(),
        CommandResult::Count(1)
    );
    assert_eq!(
        second.execute_command(count_command()).unwrap(),
        CommandResult::Count(1)
    );
    assert_eq!(accepts.load(Ordering::SeqCst), 2);
    drop(first);
    drop(second);
    handle.join().unwrap();
}

#[test]
fn tls_pool_identity_is_fixed_per_client() {
    let tls_a = wardrobe_client::ClientTlsConfig::new("ca-a.crt", "client-a.crt", "client-a.key");
    let tls_b = wardrobe_client::ClientTlsConfig::new("ca-b.crt", "client-b.crt", "client-b.key");
    let pool =
        ClientPoolConfig::new(1, Duration::from_millis(50), Duration::from_millis(50)).unwrap();
    assert!(
        WardrobeClient::open_with_pool_and_tls("wardrobe://127.0.0.1:1", pool.clone(), Some(tls_a))
            .is_err()
    );
    assert!(
        WardrobeClient::open_with_pool_and_tls("wardrobe://127.0.0.1:1", pool, Some(tls_b))
            .is_err()
    );
    assert!(
        WardrobeClient::open_with_pool_and_tls(
            "wardrobe+unix:///tmp/wardrobe.sock",
            ClientPoolConfig::default(),
            Some(wardrobe_client::ClientTlsConfig::new(
                "ca.crt",
                "client.crt",
                "client.key"
            ))
        )
        .is_err()
    );
}

#[test]
fn bounded_pool_serves_parallel_requests_and_keeps_responses_associated() {
    let (port, accepts, handle) = spawn_tcp_server(4);
    let pool = ClientPoolConfig::new(2, Duration::from_secs(2), Duration::from_secs(2)).unwrap();
    let client = Arc::new(
        WardrobeClient::open_with_pool(format!("wardrobe://127.0.0.1:{port}"), pool).unwrap(),
    );

    let workers = (0..2)
        .map(|_| {
            let client = Arc::clone(&client);
            thread::spawn(move || client.execute_command(count_command()).unwrap())
        })
        .collect::<Vec<_>>();
    let results = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect::<Vec<_>>();
    assert!(
        results
            .iter()
            .all(|result| matches!(result, CommandResult::Count(_)))
    );
    assert_eq!(accepts.load(Ordering::SeqCst), 2);
    drop(client);
    handle.join().unwrap();
}

#[test]
fn saturated_pool_times_out_acquisition() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hold = Arc::new(Mutex::new(()));
    let hold_clone = Arc::clone(&hold);
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _guard = hold_clone.lock().unwrap();
        let _ = ProtocolFrame::read_from_stream(&mut stream);
        thread::sleep(Duration::from_millis(400));
        write_result(&mut stream, CommandResult::Count(1));
    });

    let pool = ClientPoolConfig::new(1, Duration::from_millis(80), Duration::from_secs(2)).unwrap();
    let client = Arc::new(
        WardrobeClient::open_with_pool(format!("wardrobe://127.0.0.1:{port}"), pool).unwrap(),
    );
    let busy = {
        let client = Arc::clone(&client);
        thread::spawn(move || client.execute_command(count_command()))
    };
    thread::sleep(Duration::from_millis(40));
    let timed_out = client.execute_command(count_command()).unwrap_err();
    assert_eq!(timed_out.kind(), ErrorKind::TimedOut);
    let _ = busy.join().unwrap();
    server.join().unwrap();
}

#[test]
fn transport_failure_releases_capacity_and_reconnects_without_replaying() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mutations = Arc::new(AtomicUsize::new(0));
    let mutations_clone = Arc::clone(&mutations);
    let server = thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        let frame = ProtocolFrame::read_from_stream(&mut first).unwrap();
        let command: Value = serde_json::from_slice(&frame.payload).unwrap();
        assert!(command.get("upsert").is_some());
        mutations_clone.fetch_add(1, Ordering::SeqCst);
        drop(first);

        let (mut second, _) = listener.accept().unwrap();
        let frame = ProtocolFrame::read_from_stream(&mut second).unwrap();
        let command: Value = serde_json::from_slice(&frame.payload).unwrap();
        assert!(command.get("count").is_some());
        write_result(&mut second, CommandResult::Count(1));
    });

    let client = WardrobeClient::open(format!("wardrobe://127.0.0.1:{port}")).unwrap();
    let error = client
        .execute_command(Command::Upsert {
            payload: json!({"_id": "one", "title": "Ambiguous"}).into(),
            filter: OperationFilter::drawer("books"),
            options: OperationOptions::default(),
        })
        .unwrap_err();
    assert!(error.to_string().contains("outcome is unknown"));
    assert_eq!(mutations.load(Ordering::SeqCst), 1);
    assert_eq!(
        client.execute_command(count_command()).unwrap(),
        CommandResult::Count(1)
    );
    assert_eq!(mutations.load(Ordering::SeqCst), 1);
    drop(client);
    server.join().unwrap();
}

#[test]
fn server_command_errors_keep_the_pooled_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = ProtocolFrame::read_from_stream(&mut stream).unwrap();
        ProtocolFrame::new(ProtocolOpcode::Error, b"drawer is missing".to_vec())
            .write_to_stream(&mut stream)
            .unwrap();
        let _ = ProtocolFrame::read_from_stream(&mut stream).unwrap();
        write_result(&mut stream, CommandResult::Count(7));
    });

    let client = WardrobeClient::open(format!("wardrobe://127.0.0.1:{port}")).unwrap();
    let error = client.execute_command(count_command()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Other);
    assert_eq!(
        client.execute_command(count_command()).unwrap(),
        CommandResult::Count(7)
    );
    assert_eq!(client.connection_opens(), 1);
    drop(client);
    server.join().unwrap();
}

#[test]
fn malformed_and_partial_frames_discard_the_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut first, _) = listener.accept().unwrap();
        let _ = ProtocolFrame::read_from_stream(&mut first).unwrap();
        first.write_all(&[0x57, 0x44, 0x02, 0x00]).unwrap();
        drop(first);

        let (mut second, _) = listener.accept().unwrap();
        let _ = ProtocolFrame::read_from_stream(&mut second).unwrap();
        ProtocolFrame::new(ProtocolOpcode::Result, b"not-json".to_vec())
            .write_to_stream(&mut second)
            .unwrap();

        let (mut third, _) = listener.accept().unwrap();
        let _ = ProtocolFrame::read_from_stream(&mut third).unwrap();
        write_result(&mut third, CommandResult::Count(3));
    });

    let pool = ClientPoolConfig::default()
        .with_io_timeout(Duration::from_millis(200))
        .unwrap();
    let client =
        WardrobeClient::open_with_pool(format!("wardrobe://127.0.0.1:{port}"), pool).unwrap();
    assert!(client.execute_command(count_command()).is_err());
    assert!(client.execute_command(count_command()).is_err());
    assert_eq!(
        client.execute_command(count_command()).unwrap(),
        CommandResult::Count(3)
    );
    drop(client);
    server.join().unwrap();
}

#[test]
fn io_timeout_reports_ambiguous_outcome() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = ProtocolFrame::read_from_stream(&mut stream).unwrap();
        thread::sleep(Duration::from_millis(250));
    });

    let pool = ClientPoolConfig::default()
        .with_io_timeout(Duration::from_millis(50))
        .unwrap();
    let client =
        WardrobeClient::open_with_pool(format!("wardrobe://127.0.0.1:{port}"), pool).unwrap();
    let error = client.execute_command(count_command()).unwrap_err();
    assert!(
        error.kind() == ErrorKind::TimedOut
            || error.kind() == ErrorKind::WouldBlock
            || error.to_string().contains("outcome is unknown")
    );
    drop(client);
    server.join().unwrap();
}

#[cfg(unix)]
mod unix_pool {
    use super::*;
    use std::os::unix::net::{UnixListener, UnixStream};

    fn spawn_unix_server(path: &std::path::Path, commands: usize) -> thread::JoinHandle<()> {
        let listener = UnixListener::bind(path).unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for index in 0..commands {
                let _ = ProtocolFrame::read_from_stream(&mut stream).unwrap();
                write_result(&mut stream, CommandResult::Count(index + 1));
            }
        })
    }

    #[test]
    fn unix_pool_reuses_connections_and_cleans_up() {
        let path = std::env::temp_dir().join(format!("wardrobe_unix_pool_{}.sock", uuid_suffix()));
        let server = spawn_unix_server(&path, 3);
        let client = WardrobeClient::open(format!("wardrobe+unix://{}", path.display())).unwrap();
        for expected in 1..=3 {
            assert_eq!(
                client.execute_command(count_command()).unwrap(),
                CommandResult::Count(expected)
            );
        }
        assert_eq!(client.connection_opens(), 1);
        drop(client);
        server.join().unwrap();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn unix_io_timeout_discards_the_stalled_connection() {
        let path =
            std::env::temp_dir().join(format!("wardrobe_unix_pool_io_{}.sock", uuid_suffix()));
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let stalled = thread::spawn(move || {
                let _ = ProtocolFrame::read_from_stream(&mut first);
                thread::sleep(Duration::from_millis(250));
            });

            let (mut second, _) = listener.accept().unwrap();
            let _ = ProtocolFrame::read_from_stream(&mut second).unwrap();
            write_result(&mut second, CommandResult::Count(4));
            let _ = stalled.join();
        });

        let pool = ClientPoolConfig::default()
            .with_io_timeout(Duration::from_millis(50))
            .unwrap();
        let client =
            WardrobeClient::open_with_pool(format!("wardrobe+unix://{}", path.display()), pool)
                .unwrap();
        let error = client.execute_command(count_command()).unwrap_err();
        assert!(
            error.kind() == ErrorKind::TimedOut
                || error.kind() == ErrorKind::WouldBlock
                || error.to_string().contains("outcome is unknown")
        );
        assert_eq!(
            client.execute_command(count_command()).unwrap(),
            CommandResult::Count(4)
        );
        drop(client);
        server.join().unwrap();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn unix_pool_honors_limits_timeouts_and_concurrency() {
        let path =
            std::env::temp_dir().join(format!("wardrobe_unix_pool_limit_{}.sock", uuid_suffix()));
        let listener = UnixListener::bind(&path).unwrap();
        let server = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let mut streams: Vec<UnixStream> = Vec::new();
            let deadline = std::time::Instant::now() + Duration::from_secs(4);
            while streams.len() < 2 && std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((stream, _)) => streams.push(stream),
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            for stream in &mut streams {
                let _ = ProtocolFrame::read_from_stream(stream);
                thread::sleep(Duration::from_millis(150));
                write_result(stream, CommandResult::Count(1));
            }
        });

        let pool =
            ClientPoolConfig::new(2, Duration::from_millis(80), Duration::from_secs(2)).unwrap();
        let client = Arc::new(
            WardrobeClient::open_with_pool(format!("wardrobe+unix://{}", path.display()), pool)
                .unwrap(),
        );
        let workers = (0..2)
            .map(|_| {
                let client = Arc::clone(&client);
                thread::spawn(move || client.execute_command(count_command()))
            })
            .collect::<Vec<_>>();
        thread::sleep(Duration::from_millis(30));
        let timed_out = client.execute_command(count_command());
        for worker in workers {
            let _ = worker.join().unwrap();
        }
        assert!(timed_out.is_err());
        drop(client);
        server.join().unwrap();
        let _ = std::fs::remove_file(path);
    }

    fn uuid_suffix() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            .to_string()
    }
}
