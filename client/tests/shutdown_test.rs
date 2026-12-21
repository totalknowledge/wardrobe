use std::io::{ErrorKind, Read};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;
use wardrobe_client::{
    ClientPoolConfig, Command, CommandResult, OperationFilter, OperationOptions, ProtocolFrame,
    ProtocolOpcode, WardrobeClient,
};

fn count_command() -> Command {
    Command::Count {
        filter: OperationFilter::drawer("books"),
        options: OperationOptions::default(),
    }
}

fn write_result(stream: &mut impl std::io::Write, result: CommandResult) {
    ProtocolFrame::new(ProtocolOpcode::Result, serde_json::to_vec(&result).unwrap())
        .write_to_stream(stream)
        .unwrap();
}

fn spawn_holding_server(
    hold: Arc<Mutex<()>>,
    commands: usize,
) -> (u16, Arc<AtomicUsize>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_clone = Arc::clone(&accepts);
    let handle = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        let mut workers = Vec::new();
        while std::time::Instant::now() < deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    accepts_clone.fetch_add(1, Ordering::SeqCst);
                    let hold = Arc::clone(&hold);
                    workers.push(thread::spawn(move || {
                        let mut stream = stream;
                        // Windows accept() inherits the listener's nonblocking
                        // mode. Idle pooled connections must wait for the next
                        // command instead of treating WouldBlock as a drop.
                        stream.set_nonblocking(false).unwrap();
                        for _ in 0..commands {
                            match ProtocolFrame::read_from_stream(&mut stream) {
                                Ok(_) => {
                                    let _guard = hold.lock().unwrap();
                                    write_result(&mut stream, CommandResult::Count(1));
                                }
                                Err(_) => break,
                            }
                        }
                        let _ = stream.read(&mut [0]);
                    }));
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    if !workers.is_empty() && workers.iter().all(|worker| worker.is_finished()) {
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
fn concurrent_requests_share_a_bounded_pool() {
    let hold = Arc::new(Mutex::new(()));
    let (port, accepts, handle) = spawn_holding_server(Arc::clone(&hold), 8);
    let pool = ClientPoolConfig::new(2, Duration::from_secs(2), Duration::from_secs(2)).unwrap();
    let client = Arc::new(
        WardrobeClient::open_with_pool(format!("wardrobe://127.0.0.1:{port}"), pool).unwrap(),
    );
    // Opening warms one idle connection. Leave it idle long enough that a
    // nonblocking mock accept would drop it before the concurrent requests.
    thread::sleep(Duration::from_millis(50));
    let workers = (0..4)
        .map(|_| {
            let client = Arc::clone(&client);
            thread::spawn(move || client.execute_command(count_command()).unwrap())
        })
        .collect::<Vec<_>>();
    for worker in workers {
        assert_eq!(worker.join().unwrap(), CommandResult::Count(1));
    }
    assert!(accepts.load(Ordering::SeqCst) <= 2);
    drop(client);
    handle.join().unwrap();
}

#[test]
fn shutdown_wakes_waiters_and_finishes_in_flight_work() {
    let hold = Arc::new(Mutex::new(()));
    let guard = hold.lock().unwrap();
    let (port, _, handle) = spawn_holding_server(Arc::clone(&hold), 2);
    let pool = ClientPoolConfig::new(1, Duration::from_secs(5), Duration::from_secs(2)).unwrap();
    let client = Arc::new(
        WardrobeClient::open_with_pool(format!("wardrobe://127.0.0.1:{port}"), pool).unwrap(),
    );
    let started = Arc::new(Barrier::new(2));
    let in_flight = {
        let client = Arc::clone(&client);
        let started = Arc::clone(&started);
        thread::spawn(move || {
            started.wait();
            client.execute_command(count_command())
        })
    };
    started.wait();
    thread::sleep(Duration::from_millis(50));
    let waiter = {
        let client = Arc::clone(&client);
        thread::spawn(move || client.execute_command(count_command()))
    };
    thread::sleep(Duration::from_millis(50));
    client.shutdown();
    let waiter_error = waiter.join().unwrap().unwrap_err();
    assert_eq!(waiter_error.kind(), ErrorKind::NotConnected);
    drop(guard);
    assert_eq!(in_flight.join().unwrap().unwrap(), CommandResult::Count(1));
    assert!(client.execute_command(count_command()).is_err());
    drop(client);
    handle.join().unwrap();
}

#[test]
fn repeated_open_and_close_releases_pool_resources() {
    let hold = Arc::new(Mutex::new(()));
    let (port, accepts, handle) = spawn_holding_server(hold, 1);
    for _ in 0..8 {
        let client = WardrobeClient::open(format!("wardrobe://127.0.0.1:{port}")).unwrap();
        assert_eq!(
            client.execute_command(count_command()).unwrap(),
            CommandResult::Count(1)
        );
        client.close();
    }
    assert!(accepts.load(Ordering::SeqCst) >= 8);
    handle.join().unwrap();
}

#[test]
fn saturated_waiters_timeout_without_deadlock() {
    let hold = Arc::new(Mutex::new(()));
    let guard = hold.lock().unwrap();
    let (port, _, handle) = spawn_holding_server(Arc::clone(&hold), 2);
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
    drop(guard);
    assert_eq!(busy.join().unwrap().unwrap(), CommandResult::Count(1));
    drop(client);
    handle.join().unwrap();
}
