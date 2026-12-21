use serde_json::Value;
use std::io::Read;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;
use wardrobe_client::{
    AccessMode, AccessModeError, Command, CommandResult, OperationFilter, OperationOptions,
    ProtocolFrame, ProtocolOpcode, WardrobeClient,
};

fn count_command() -> Command {
    Command::Count {
        filter: OperationFilter::drawer("books"),
        options: OperationOptions::default(),
    }
}

fn delete_command() -> Command {
    Command::Delete {
        filter: OperationFilter::drawer("books"),
        options: OperationOptions::default(),
    }
}

fn write_result(stream: &mut impl std::io::Write, result: CommandResult) {
    ProtocolFrame::new(ProtocolOpcode::Result, serde_json::to_vec(&result).unwrap())
        .write_to_stream(stream)
        .unwrap();
}

fn spawn_counting_server(
    expected_commands: usize,
) -> (u16, Arc<AtomicUsize>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let dispatched = Arc::new(AtomicUsize::new(0));
    let dispatched_clone = Arc::clone(&dispatched);
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        for _ in 0..expected_commands {
            match ProtocolFrame::read_from_stream(&mut stream) {
                Ok(frame) => {
                    dispatched_clone.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(frame.opcode, ProtocolOpcode::Command);
                    let command: Value = serde_json::from_slice(&frame.payload).unwrap();
                    assert!(
                        command.get("count").is_some(),
                        "unexpected command {command}"
                    );
                    write_result(&mut stream, CommandResult::Count(1));
                }
                Err(_) => break,
            }
        }
        let _ = stream.read(&mut [0]);
    });
    (port, dispatched, handle)
}

#[test]
fn remote_read_only_rejects_mutations_before_network_dispatch() {
    let (port, dispatched, handle) = spawn_counting_server(1);
    let client = WardrobeClient::open_with_mode(
        format!("wardrobe://127.0.0.1:{port}"),
        AccessMode::ReadOnly,
    )
    .unwrap();
    assert_eq!(client.access_mode(), AccessMode::ReadOnly);
    assert_eq!(
        client.execute_command(count_command()).unwrap(),
        CommandResult::Count(1)
    );

    let error = client.execute_command(delete_command()).unwrap_err();
    let violation = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<AccessModeError>())
        .expect("typed access mode error");
    assert_eq!(violation.configured_mode, AccessMode::ReadOnly);
    assert_eq!(violation.required_mode, AccessMode::ReadWrite);
    assert_eq!(dispatched.load(Ordering::SeqCst), 1);

    let json_error = client
        .execute_json(&serde_json::to_string(&delete_command()).unwrap())
        .unwrap_err();
    assert!(json_error.to_string().contains("ReadOnly"));
    assert_eq!(dispatched.load(Ordering::SeqCst), 1);
    client.close();
    handle.join().unwrap();
}

#[test]
fn remote_read_write_still_dispatches_mutations() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let frame = ProtocolFrame::read_from_stream(&mut stream).unwrap();
        let command: Value = serde_json::from_slice(&frame.payload).unwrap();
        assert!(command.get("delete").is_some());
        write_result(
            &mut stream,
            CommandResult::Delete(wardrobe_client::DeleteResult { deleted: 1 }),
        );
        let _ = stream.read(&mut [0]);
    });
    let client = WardrobeClient::open(format!("wardrobe://127.0.0.1:{port}")).unwrap();
    assert_eq!(client.access_mode(), AccessMode::ReadWrite);
    assert_eq!(
        client.execute_command(delete_command()).unwrap(),
        CommandResult::Delete(wardrobe_client::DeleteResult { deleted: 1 })
    );
    client.close();
    handle.join().unwrap();
}

#[test]
fn remote_read_only_allows_read_batches_and_rejects_transactions() {
    let (port, dispatched, handle) = spawn_counting_server(1);
    let client = WardrobeClient::open_with_mode(
        format!("wardrobe://127.0.0.1:{port}"),
        AccessMode::ReadOnly,
    )
    .unwrap();
    let _ = client.execute_command(count_command()).unwrap();
    let batch_error = client
        .execute_command(Command::Batch {
            commands: vec![count_command(), delete_command()],
        })
        .unwrap_err();
    assert!(batch_error.to_string().contains("ReadOnly"));
    let tx_error = match client.begin_transaction() {
        Ok(_) => panic!("read-only client should reject transactions"),
        Err(error) => error,
    };
    assert!(tx_error.to_string().contains("ReadOnly"));
    assert_eq!(dispatched.load(Ordering::SeqCst), 1);
    client.close();
    handle.join().unwrap();
}

#[test]
fn open_with_mode_read_write_keeps_default_remote_behavior() {
    let (port, _, handle) = spawn_counting_server(1);
    let client = WardrobeClient::open_with_mode(
        format!("wardrobe://127.0.0.1:{port}"),
        AccessMode::ReadWrite,
    )
    .unwrap();
    assert_eq!(
        client.execute_command(count_command()).unwrap(),
        CommandResult::Count(1)
    );
    client.close();
    handle.join().unwrap();
}
