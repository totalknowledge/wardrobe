use std::io::{self, Error, ErrorKind};
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use wardrobe_embedded::{
    AccessMode, ClientPoolConfig, CreateRequest, OperationFilter, OperationOptions, WardrobeClient,
    WardrobeEngine,
};
use wardrobe_server::serve_tcp_listener;

#[derive(Debug, Clone)]
pub struct LifecycleSample {
    pub name: String,
    pub operations: usize,
    pub errors: usize,
    pub connection_opens: u64,
    pub throughput_ops_per_sec: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub rss_kib: u64,
}

pub fn run_lifecycle_pooling_benchmark() -> io::Result<String> {
    let work_dir = std::env::temp_dir().join(format!(
        "wardrobe-lifecycle-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&work_dir)?;
    let engine = Arc::new(WardrobeEngine::open(work_dir.to_string_lossy().as_ref())?);
    engine.create(CreateRequest::wardrobe("library"))?;
    engine.create(CreateRequest::bay("library", "public"))?;
    engine.create(CreateRequest::drawer("library", "public", "book"))?;
    engine.upsert(
        serde_json::json!({"_id": "seed", "title": "Seed"}),
        OperationFilter::drawer("library/public/book"),
        None::<OperationOptions>,
    )?;

    drop(engine);

    let operations = 200;
    let mut samples = Vec::new();
    samples.push(measure_local_stateless(&work_dir, operations)?);
    samples.push(measure_local_persistent(&work_dir, operations)?);
    samples.push(measure_local_stateless_rw(&work_dir, operations)?);
    samples.push(measure_local_persistent_rw(&work_dir, operations)?);
    samples.push(measure_c_abi_stateless(&work_dir, operations)?);
    samples.push(measure_c_abi_persistent(&work_dir, operations)?);
    samples.push(measure_c_abi_stateless_rw(&work_dir, operations)?);
    samples.push(measure_c_abi_persistent_rw(&work_dir, operations)?);

    let engine = Arc::new(WardrobeEngine::open(work_dir.to_string_lossy().as_ref())?);
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let server_engine = Arc::clone(&engine);
    let server = thread::spawn(move || serve_tcp_listener(listener, server_engine, Some(16)));
    thread::sleep(Duration::from_millis(50));
    let uri = format!("wardrobe://{address}");

    samples.push(measure_remote(&uri, 1, 1, false, operations)?);
    samples.push(measure_remote(&uri, 1, 4, false, operations)?);
    samples.push(measure_remote(&uri, 4, 4, false, operations)?);
    samples.push(measure_remote(&uri, 1, 1, true, operations)?);
    samples.push(measure_remote(&uri, 4, 4, true, operations)?);

    drop(engine);
    let _ = server.join();
    let _ = std::fs::remove_dir_all(&work_dir);

    Ok(render_lifecycle_report(&samples))
}

fn measure_local_stateless(
    path: &std::path::Path,
    operations: usize,
) -> io::Result<LifecycleSample> {
    let target = path.to_string_lossy().to_string();
    measure("local-stateless-ro", operations, 0, || {
        let client = WardrobeClient::open(&target)?;
        client.count(
            OperationFilter::drawer("library/public/book"),
            None::<OperationOptions>,
        )?;
        Ok(())
    })
}

fn measure_local_stateless_rw(
    path: &std::path::Path,
    operations: usize,
) -> io::Result<LifecycleSample> {
    let target = path.to_string_lossy().to_string();
    measure("local-stateless-rw", operations, 0, || {
        let client = WardrobeClient::open(&target)?;
        client.upsert(
            serde_json::json!({"_id": format!("stateless-{}", uuid_suffix()), "title": "Bench"}),
            OperationFilter::drawer("library/public/book"),
            None::<OperationOptions>,
        )?;
        Ok(())
    })
}

fn measure_local_persistent(
    path: &std::path::Path,
    operations: usize,
) -> io::Result<LifecycleSample> {
    let client = WardrobeClient::open(path.to_string_lossy().as_ref())?;
    measure("local-persistent-ro", operations, 0, || {
        client.count(
            OperationFilter::drawer("library/public/book"),
            None::<OperationOptions>,
        )?;
        Ok(())
    })
}

fn measure_local_persistent_rw(
    path: &std::path::Path,
    operations: usize,
) -> io::Result<LifecycleSample> {
    let client = WardrobeClient::open(path.to_string_lossy().as_ref())?;
    let mut index = 0usize;
    measure("local-persistent-rw", operations, 0, || {
        client.upsert(
            serde_json::json!({"_id": format!("persistent-{index}"), "title": "Bench"}),
            OperationFilter::drawer("library/public/book"),
            None::<OperationOptions>,
        )?;
        index += 1;
        Ok(())
    })
}

#[allow(unsafe_code)]
fn measure_c_abi_stateless(
    path: &std::path::Path,
    operations: usize,
) -> io::Result<LifecycleSample> {
    let target = std::ffi::CString::new(path.to_string_lossy().as_bytes())
        .map_err(|error| Error::new(ErrorKind::InvalidInput, error))?;
    let command = std::ffi::CString::new(
        r#"{"count":{"filter":{"Drawer":"library/public/book"},"options":{}}}"#,
    )
    .unwrap();
    measure("c-abi-stateless-ro", operations, 0, || {
        let result =
            unsafe { wardrobe_c::wardrobe_execute_command(target.as_ptr(), command.as_ptr()) };
        if result.is_null() {
            return Err(Error::other("C ABI stateless command failed"));
        }
        unsafe { wardrobe_c::wardrobe_free_string(result) };
        Ok(())
    })
}

#[allow(unsafe_code)]
fn measure_c_abi_persistent(
    path: &std::path::Path,
    operations: usize,
) -> io::Result<LifecycleSample> {
    let target = std::ffi::CString::new(path.to_string_lossy().as_bytes())
        .map_err(|error| Error::new(ErrorKind::InvalidInput, error))?;
    let command = std::ffi::CString::new(
        r#"{"count":{"filter":{"Drawer":"library/public/book"},"options":{}}}"#,
    )
    .unwrap();
    let mut error = std::ptr::null_mut();
    let handle =
        unsafe { wardrobe_c::wardrobe_open(target.as_ptr(), 0, std::ptr::null(), &mut error) };
    if handle.is_null() {
        return Err(Error::other("C ABI persistent open failed"));
    }
    let sample = measure("c-abi-persistent-ro", operations, 0, || {
        let result = unsafe { wardrobe_c::wardrobe_execute(handle, command.as_ptr()) };
        if result.is_null() {
            return Err(Error::other("C ABI persistent command failed"));
        }
        unsafe { wardrobe_c::wardrobe_free_string(result) };
        Ok(())
    })?;
    unsafe { wardrobe_c::wardrobe_close(handle) };
    Ok(sample)
}

#[allow(unsafe_code)]
fn measure_c_abi_stateless_rw(
    path: &std::path::Path,
    operations: usize,
) -> io::Result<LifecycleSample> {
    let target = std::ffi::CString::new(path.to_string_lossy().as_bytes())
        .map_err(|error| Error::new(ErrorKind::InvalidInput, error))?;
    measure("c-abi-stateless-rw", operations, 0, || {
        let command = std::ffi::CString::new(format!(
            r#"{{"upsert":{{"payload":{{"_id":"c-stateless-{}","title":"Bench"}},"filter":{{"Drawer":"library/public/book"}},"options":{{}}}}}}"#,
            uuid_suffix()
        ))
        .unwrap();
        let result =
            unsafe { wardrobe_c::wardrobe_execute_command(target.as_ptr(), command.as_ptr()) };
        if result.is_null() {
            return Err(Error::other("C ABI stateless write failed"));
        }
        unsafe { wardrobe_c::wardrobe_free_string(result) };
        Ok(())
    })
}

#[allow(unsafe_code)]
fn measure_c_abi_persistent_rw(
    path: &std::path::Path,
    operations: usize,
) -> io::Result<LifecycleSample> {
    let target = std::ffi::CString::new(path.to_string_lossy().as_bytes())
        .map_err(|error| Error::new(ErrorKind::InvalidInput, error))?;
    let mut error = std::ptr::null_mut();
    let handle =
        unsafe { wardrobe_c::wardrobe_open(target.as_ptr(), 0, std::ptr::null(), &mut error) };
    if handle.is_null() {
        return Err(Error::other("C ABI persistent write open failed"));
    }
    let mut index = 0usize;
    let sample = measure("c-abi-persistent-rw", operations, 0, || {
        let command = std::ffi::CString::new(format!(
            r#"{{"upsert":{{"payload":{{"_id":"c-persistent-{index}","title":"Bench"}},"filter":{{"Drawer":"library/public/book"}},"options":{{}}}}}}"#
        ))
        .unwrap();
        let result = unsafe { wardrobe_c::wardrobe_execute(handle, command.as_ptr()) };
        if result.is_null() {
            return Err(Error::other("C ABI persistent write failed"));
        }
        unsafe { wardrobe_c::wardrobe_free_string(result) };
        index += 1;
        Ok(())
    })?;
    unsafe { wardrobe_c::wardrobe_close(handle) };
    Ok(sample)
}

fn measure_remote(
    uri: &str,
    max_connections: usize,
    concurrency: usize,
    writes: bool,
    operations: usize,
) -> io::Result<LifecycleSample> {
    let pool = ClientPoolConfig::new(
        max_connections,
        Duration::from_secs(5),
        Duration::from_secs(5),
    )?;
    let client = Arc::new(if writes {
        WardrobeClient::open_with_pool(uri, pool)?
    } else {
        WardrobeClient::open_with_mode_and_pool(uri, AccessMode::ReadOnly, pool)?
    });
    let name = format!(
        "remote-{}-pool{}-c{}",
        if writes { "rw" } else { "ro" },
        max_connections,
        concurrency
    );
    let sample = measure_concurrent(name, operations, concurrency, {
        let client = Arc::clone(&client);
        move |index| {
            if writes {
                client.upsert(
                    serde_json::json!({"_id": format!("book-{index}"), "title": "Bench"}),
                    OperationFilter::drawer("library/public/book"),
                    None::<OperationOptions>,
                )?;
            } else {
                client.count(
                    OperationFilter::drawer("library/public/book"),
                    None::<OperationOptions>,
                )?;
            }
            Ok(())
        }
    })?;
    Ok(LifecycleSample {
        connection_opens: client.connection_opens(),
        ..sample
    })
}

fn measure(
    name: &str,
    operations: usize,
    connection_opens: u64,
    mut op: impl FnMut() -> io::Result<()>,
) -> io::Result<LifecycleSample> {
    let started = Instant::now();
    let mut latencies = Vec::with_capacity(operations);
    let mut errors = 0usize;
    for _ in 0..operations {
        let op_started = Instant::now();
        if op().is_err() {
            errors += 1;
        }
        latencies.push(op_started.elapsed());
    }
    latencies.sort();
    let elapsed = started.elapsed().as_secs_f64().max(0.000_001);
    Ok(LifecycleSample {
        name: name.to_string(),
        operations,
        errors,
        connection_opens,
        throughput_ops_per_sec: (operations.saturating_sub(errors) as f64) / elapsed,
        p50_ms: percentile_ms(&latencies, 0.50),
        p95_ms: percentile_ms(&latencies, 0.95),
        p99_ms: percentile_ms(&latencies, 0.99),
        rss_kib: current_rss_kib(),
    })
}

fn measure_concurrent(
    name: String,
    operations: usize,
    concurrency: usize,
    op: impl Fn(usize) -> io::Result<()> + Send + Sync,
) -> io::Result<LifecycleSample> {
    let started = Instant::now();
    let latencies = std::sync::Mutex::new(Vec::with_capacity(operations));
    let errors = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for worker in 0..concurrency {
            let latencies = &latencies;
            let errors = &errors;
            let op = &op;
            scope.spawn(move || {
                let mut index = worker;
                while index < operations {
                    let op_started = Instant::now();
                    if op(index).is_err() {
                        errors.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    latencies
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(op_started.elapsed());
                    index += concurrency;
                }
            });
        }
    });
    let mut samples = latencies.into_inner().unwrap_or_default();
    samples.sort();
    let elapsed = started.elapsed().as_secs_f64().max(0.000_001);
    let errors = errors.load(std::sync::atomic::Ordering::Relaxed);
    Ok(LifecycleSample {
        name,
        operations,
        errors,
        connection_opens: 0,
        throughput_ops_per_sec: (operations.saturating_sub(errors) as f64) / elapsed,
        p50_ms: percentile_ms(&samples, 0.50),
        p95_ms: percentile_ms(&samples, 0.95),
        p99_ms: percentile_ms(&samples, 0.99),
        rss_kib: current_rss_kib(),
    })
}

fn percentile_ms(samples: &[Duration], percentile: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let index = ((samples.len() as f64 - 1.0) * percentile).round() as usize;
    samples[index.min(samples.len() - 1)].as_secs_f64() * 1000.0
}

fn current_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|statm| statm.split_whitespace().nth(1)?.parse::<u64>().ok())
        .map(|pages| pages * 4)
        .unwrap_or(0)
}

fn uuid_suffix() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .to_string()
}

fn render_lifecycle_report(samples: &[LifecycleSample]) -> String {
    let mut markdown = String::from("# Wardrobe lifecycle and connection pooling benchmark\n\n");
    markdown.push_str(&format!(
        "Environment: {} {}, {} logical CPUs. Default engine durability. Each row runs the same count or upsert command against one drawer.\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::thread::available_parallelism()
            .map(|value| value.get())
            .unwrap_or(0)
    ));
    markdown.push_str("Configuration: local rows compare opening a client per operation with one persistent handle. Remote rows compare pool size 1 with pool size 4 at concurrency 1 and 4. Connection opens include the warmup connection created when the remote client opens. Server `--connection-pool-limit` is 16.\n");
    markdown.push_str("This run records measured throughput, latency percentiles, connection opens, resident memory, and errors. It does not claim a speedup unless the table shows one.\n\n");
    markdown.push_str("| Workload | Ops | Errors | Conn opens | Throughput ops/s | p50 ms | p95 ms | p99 ms | RSS KiB |\n");
    markdown.push_str("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for sample in samples {
        markdown.push_str(&format!(
            "| {} | {} | {} | {} | {:.1} | {:.3} | {:.3} | {:.3} | {} |\n",
            sample.name,
            sample.operations,
            sample.errors,
            sample.connection_opens,
            sample.throughput_ops_per_sec,
            sample.p50_ms,
            sample.p95_ms,
            sample.p99_ms,
            sample.rss_kib
        ));
    }
    markdown
        .push_str("\nReproduce with `cargo run -p wardrobe-benchmark -- --lifecycle-pooling`.\n");
    markdown
}

pub fn lifecycle_pooling_requested(args: &[String]) -> bool {
    args.iter().any(|arg| arg == "--lifecycle-pooling")
}
