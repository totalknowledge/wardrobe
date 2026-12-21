use std::ffi::{CStr, CString};
use std::io::{Error, Result};
use std::os::raw::{c_char, c_int};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr;
use wardrobe_embedded::{
    AccessMode, AlterRequest, ClientTlsConfig, Command, CommandResult, DocumentValue, FilterInput,
    OperationFilter, OperationOptions, StatusRequest, WardrobeClient,
};

#[repr(C)]
pub struct WardrobeCStatus {
    pub ok: c_int,
    pub wardrobe_count: usize,
}

pub struct WardrobeCClient {
    client: WardrobeClient,
}

#[unsafe(no_mangle)]
pub extern "C" fn wardrobe_version() -> *const c_char {
    static VERSION: &str = concat!("wardrobe-cabi-", env!("CARGO_PKG_VERSION"), "\0");
    VERSION.as_ptr().cast()
}

/// # Safety
/// A non-null pointer must be an outstanding string returned by this library.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_free_string(value: *mut c_char) {
    let _ = catch_unwind(|| {
        if !value.is_null() {
            drop(unsafe { CString::from_raw(value) });
        }
    });
}

/// # Safety
/// A non-null buffer with non-zero length must be an outstanding slice returned
/// by `wardrobe_execute_bson` from this library with the exact same length.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_free_bytes(buffer: *mut u8, length: usize) {
    let _ = catch_unwind(|| {
        if !buffer.is_null() && length > 0 {
            let slice_ptr = ptr::slice_from_raw_parts_mut(buffer, length);
            drop(unsafe { Box::from_raw(slice_ptr) });
        }
    });
}

unsafe fn input<'a>(value: *const c_char) -> Result<&'a str> {
    if value.is_null() {
        return Err(Error::new(
            std::io::ErrorKind::InvalidInput,
            "missing C string",
        ));
    }
    unsafe { CStr::from_ptr(value) }
        .to_str()
        .map_err(|error| Error::new(std::io::ErrorKind::InvalidInput, error))
}

fn parse_command(command_json: &str) -> Result<Command> {
    Command::from_bytes(command_json.as_bytes()).map_err(|error| {
        Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Failed to deserialize command JSON: {error}"),
        )
    })
}

unsafe fn required_bytes<'a>(ptr: *const u8, length: usize, label: &str) -> Result<&'a [u8]> {
    if ptr.is_null() {
        return Err(Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("missing Wardrobe {label} buffer"),
        ));
    }
    if length == 0 {
        return Err(Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Wardrobe {label} buffer cannot be empty"),
        ));
    }
    if length > isize::MAX as usize {
        return Err(Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid Wardrobe {label} buffer length"),
        ));
    }
    Ok(unsafe { std::slice::from_raw_parts(ptr, length) })
}

unsafe fn optional_bytes<'a>(
    ptr: *const u8,
    length: usize,
    label: &str,
) -> Result<Option<&'a [u8]>> {
    if ptr.is_null() {
        if length == 0 {
            return Ok(None);
        }
        return Err(Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("missing Wardrobe {label} buffer"),
        ));
    }
    if length == 0 {
        return Ok(None);
    }
    if length > isize::MAX as usize {
        return Err(Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid Wardrobe {label} buffer length"),
        ));
    }
    Ok(Some(unsafe { std::slice::from_raw_parts(ptr, length) }))
}

unsafe fn optional_filter_bytes(
    filter: *const u8,
    filter_length: usize,
) -> Result<OperationFilter> {
    match unsafe { optional_bytes(filter, filter_length, "filter") }? {
        Some(bytes) => OperationFilter::from_bytes(bytes),
        None => Ok(OperationFilter::None),
    }
}

unsafe fn optional_options_bytes(
    options: *const u8,
    options_length: usize,
) -> Result<OperationOptions> {
    match unsafe { optional_bytes(options, options_length, "options") }? {
        Some(bytes) => OperationOptions::from_bytes(bytes),
        None => Ok(OperationOptions::default()),
    }
}

unsafe fn optional_filter_json(filter_json: *const c_char) -> Result<OperationFilter> {
    if filter_json.is_null() {
        return Ok(OperationFilter::None);
    }
    let text = unsafe { input(filter_json) }?;
    if text.trim().is_empty() {
        return Ok(OperationFilter::None);
    }
    text.into_operation_filter()
}

unsafe fn optional_options_json(options_json: *const c_char) -> Result<OperationOptions> {
    if options_json.is_null() {
        return Ok(OperationOptions::default());
    }
    let text = unsafe { input(options_json) }?;
    if text.trim().is_empty() {
        return Ok(OperationOptions::default());
    }
    OperationOptions::from_json_str(text)
}

unsafe fn bson_buffer_result(
    out_result: *mut *mut u8,
    out_result_length: *mut usize,
    out_error: *mut *mut c_char,
    operation: impl FnOnce() -> Result<Vec<u8>>,
) -> c_int {
    if !out_result.is_null() {
        unsafe { out_result.write(ptr::null_mut()) };
    }
    if !out_result_length.is_null() {
        unsafe { out_result_length.write(0) };
    }
    if !out_error.is_null() {
        unsafe { out_error.write(ptr::null_mut()) };
    }

    let execution = catch_unwind(AssertUnwindSafe(|| -> Result<Vec<u8>> {
        if out_result.is_null() || out_result_length.is_null() {
            return Err(Error::new(
                std::io::ErrorKind::InvalidInput,
                "missing Wardrobe BSON output buffer parameter",
            ));
        }
        operation()
    }));

    match execution {
        Ok(Ok(result_bytes)) => {
            let boxed = result_bytes.into_boxed_slice();
            let length = boxed.len();
            if length > 0 {
                let raw = Box::into_raw(boxed) as *mut u8;
                unsafe {
                    out_result.write(raw);
                    out_result_length.write(length);
                }
            }
            1
        }
        Ok(Err(error)) => {
            if !out_error.is_null() {
                unsafe { out_error.write(error_json(error)) };
            }
            0
        }
        Err(_) => {
            if !out_error.is_null() {
                unsafe { out_error.write(error_json("Wardrobe client panicked")) };
            }
            0
        }
    }
}

unsafe fn live_handle<'a>(handle: *mut WardrobeCClient) -> Result<&'a WardrobeCClient> {
    unsafe { handle.as_ref() }.ok_or_else(|| {
        Error::new(
            std::io::ErrorKind::InvalidInput,
            "missing Wardrobe client handle",
        )
    })
}

fn owned_string(value: String) -> *mut c_char {
    CString::new(value).map_or(ptr::null_mut(), CString::into_raw)
}

fn error_json(error: impl ToString) -> *mut c_char {
    owned_string(serde_json::json!({"error": error.to_string()}).to_string())
}

fn json_result(operation: impl FnOnce() -> Result<CommandResult>) -> *mut c_char {
    match catch_unwind(AssertUnwindSafe(|| {
        match operation().and_then(|result| serde_json::to_string(&result).map_err(Error::other)) {
            Ok(json) => owned_string(json),
            Err(error) => error_json(error),
        }
    })) {
        Ok(value) => value,
        Err(_) => error_json("Wardrobe client panicked"),
    }
}

/// # Safety
/// String pointers must reference readable NUL-terminated strings when non-null.
/// A non-null error output must point to writable storage for a string pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_open(
    target: *const c_char,
    access_mode: c_int,
    profile: *const c_char,
    out_error: *mut *mut c_char,
) -> *mut WardrobeCClient {
    if !out_error.is_null() {
        unsafe { out_error.write(ptr::null_mut()) };
    }
    let open = catch_unwind(|| -> Result<WardrobeClient> {
        let target = unsafe { input(target) }?;
        let mode = match access_mode {
            0 => AccessMode::ReadWrite,
            1 => AccessMode::ReadOnly,
            _ => {
                return Err(Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid Wardrobe access mode",
                ));
            }
        };
        open_client(
            target,
            mode,
            profile,
            wardrobe_embedded::ClientPoolConfig::default(),
        )
    });

    finish_open(open, out_error)
}

fn open_client(
    target: &str,
    mode: AccessMode,
    profile: *const c_char,
    pool: wardrobe_embedded::ClientPoolConfig,
) -> Result<WardrobeClient> {
    if profile.is_null() {
        if pool == wardrobe_embedded::ClientPoolConfig::default() {
            return WardrobeClient::open_with_mode(target, mode);
        }
        return WardrobeClient::open_with_options_and_pool(target, mode, None, pool);
    }
    let tls = ClientTlsConfig::from_profile(unsafe { input(profile) }?)?;
    WardrobeClient::open_with_options_and_pool(target, mode, Some(tls), pool)
}

fn finish_open(
    open: std::thread::Result<Result<WardrobeClient>>,
    out_error: *mut *mut c_char,
) -> *mut WardrobeCClient {
    let error = match open {
        Ok(Ok(client)) => return Box::into_raw(Box::new(WardrobeCClient { client })),
        Ok(Err(error)) => error.to_string(),
        Err(_) => String::from("Wardrobe client panicked"),
    };
    if !out_error.is_null() {
        unsafe { out_error.write(error_json(error)) };
    }
    ptr::null_mut()
}

/// # Safety
/// String pointers must reference readable NUL-terminated strings when non-null.
/// A non-null error output must point to writable storage for a string pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_open_with_pool(
    target: *const c_char,
    access_mode: c_int,
    profile: *const c_char,
    max_connections: usize,
    acquisition_timeout_ms: u64,
    connect_timeout_ms: u64,
    out_error: *mut *mut c_char,
) -> *mut WardrobeCClient {
    if !out_error.is_null() {
        unsafe { out_error.write(ptr::null_mut()) };
    }
    let open = catch_unwind(|| -> Result<WardrobeClient> {
        let target = unsafe { input(target) }?;
        let mode = match access_mode {
            0 => AccessMode::ReadWrite,
            1 => AccessMode::ReadOnly,
            _ => {
                return Err(Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid Wardrobe access mode",
                ));
            }
        };
        let pool = wardrobe_embedded::ClientPoolConfig::new(
            max_connections,
            std::time::Duration::from_millis(acquisition_timeout_ms),
            std::time::Duration::from_millis(connect_timeout_ms),
        )?;
        open_client(target, mode, profile, pool)
    });

    finish_open(open, out_error)
}

/// # Safety
/// A non-null handle must be live and exclusively available for this call.
/// A non-null command must point to a readable NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_execute(
    handle: *mut WardrobeCClient,
    command_json: *const c_char,
) -> *mut c_char {
    json_result(|| {
        let handle = unsafe { live_handle(handle) }?;
        let command = parse_command(unsafe { input(command_json) }?)?;
        handle.client.execute_command(command)
    })
}

/// # Safety
/// A non-null handle must be live and exclusively available for this call.
/// A non-null command must point to a readable NUL-terminated UTF-8 JSON string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_execute_json(
    handle: *mut WardrobeCClient,
    command_json: *const c_char,
) -> *mut c_char {
    unsafe { wardrobe_execute(handle, command_json) }
}

/// # Safety
/// A non-null handle must be live and exclusively available for this call.
/// When `command_length > 0`, `command_bson` must point to `command_length` readable bytes.
/// `out_result` and `out_result_length` must point to writable storage when non-null.
/// `out_error` must point to writable storage for a string pointer when non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_execute_bson(
    handle: *mut WardrobeCClient,
    command_bson: *const u8,
    command_length: usize,
    out_result: *mut *mut u8,
    out_result_length: *mut usize,
    out_error: *mut *mut c_char,
) -> c_int {
    unsafe {
        bson_buffer_result(out_result, out_result_length, out_error, || {
            let handle = live_handle(handle)?;
            let command_bytes = required_bytes(command_bson, command_length, "BSON command")?;
            handle.client.execute_bson(command_bytes)
        })
    }
}

/// # Safety
/// `handle` must be a live client handle. Non-null byte buffers must be readable for their lengths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_upsert(
    handle: *mut WardrobeCClient,
    payload: *const u8,
    payload_length: usize,
    filter: *const u8,
    filter_length: usize,
    options: *const u8,
    options_length: usize,
    out_result: *mut *mut u8,
    out_result_length: *mut usize,
    out_error: *mut *mut c_char,
) -> c_int {
    unsafe {
        bson_buffer_result(out_result, out_result_length, out_error, || {
            let handle = live_handle(handle)?;
            let payload_bytes = required_bytes(payload, payload_length, "payload")?;
            let payload = DocumentValue::from_bytes(payload_bytes)?;
            let filter = optional_filter_bytes(filter, filter_length)?;
            let options = optional_options_bytes(options, options_length)?;
            let command = Command::Upsert {
                payload,
                filter,
                options,
            };
            handle.client.execute_command(command)?.to_bson_vec()
        })
    }
}

/// # Safety
/// `handle` must be a live client handle. Non-null byte buffers must be readable for their lengths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_read(
    handle: *mut WardrobeCClient,
    filter: *const u8,
    filter_length: usize,
    options: *const u8,
    options_length: usize,
    out_result: *mut *mut u8,
    out_result_length: *mut usize,
    out_error: *mut *mut c_char,
) -> c_int {
    unsafe {
        bson_buffer_result(out_result, out_result_length, out_error, || {
            let handle = live_handle(handle)?;
            let filter = optional_filter_bytes(filter, filter_length)?;
            let options = optional_options_bytes(options, options_length)?;
            let command = Command::Read { filter, options };
            handle.client.execute_command(command)?.to_bson_vec()
        })
    }
}

/// # Safety
/// `handle` must be a live client handle. Non-null byte buffers must be readable for their lengths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_delete(
    handle: *mut WardrobeCClient,
    filter: *const u8,
    filter_length: usize,
    options: *const u8,
    options_length: usize,
    out_result: *mut *mut u8,
    out_result_length: *mut usize,
    out_error: *mut *mut c_char,
) -> c_int {
    unsafe {
        bson_buffer_result(out_result, out_result_length, out_error, || {
            let handle = live_handle(handle)?;
            let filter = optional_filter_bytes(filter, filter_length)?;
            let options = optional_options_bytes(options, options_length)?;
            let command = Command::Delete { filter, options };
            handle.client.execute_command(command)?.to_bson_vec()
        })
    }
}

/// # Safety
/// `handle` must be a live client handle. Non-null byte buffers must be readable for their lengths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_inspect(
    handle: *mut WardrobeCClient,
    filter: *const u8,
    filter_length: usize,
    options: *const u8,
    options_length: usize,
    out_result: *mut *mut u8,
    out_result_length: *mut usize,
    out_error: *mut *mut c_char,
) -> c_int {
    unsafe {
        bson_buffer_result(out_result, out_result_length, out_error, || {
            let handle = live_handle(handle)?;
            let filter = optional_filter_bytes(filter, filter_length)?;
            let options = optional_options_bytes(options, options_length)?;
            let command = Command::Inspect { filter, options };
            handle.client.execute_command(command)?.to_bson_vec()
        })
    }
}

/// # Safety
/// `handle` must be a live client handle. Non-null byte buffers must be readable for their lengths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_count(
    handle: *mut WardrobeCClient,
    filter: *const u8,
    filter_length: usize,
    options: *const u8,
    options_length: usize,
    out_result: *mut *mut u8,
    out_result_length: *mut usize,
    out_error: *mut *mut c_char,
) -> c_int {
    unsafe {
        bson_buffer_result(out_result, out_result_length, out_error, || {
            let handle = live_handle(handle)?;
            let filter = optional_filter_bytes(filter, filter_length)?;
            let options = optional_options_bytes(options, options_length)?;
            let command = Command::Count { filter, options };
            handle.client.execute_command(command)?.to_bson_vec()
        })
    }
}

/// # Safety
/// `handle` must be a live client handle. Non-null strings must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_upsert_json(
    handle: *mut WardrobeCClient,
    payload_json: *const c_char,
    filter_json: *const c_char,
    options_json: *const c_char,
) -> *mut c_char {
    json_result(|| {
        let handle = unsafe { live_handle(handle) }?;
        let payload = DocumentValue::from_bytes(unsafe { input(payload_json) }?.as_bytes())?;
        let filter = unsafe { optional_filter_json(filter_json) }?;
        let options = unsafe { optional_options_json(options_json) }?;
        handle.client.execute_command(Command::Upsert {
            payload,
            filter,
            options,
        })
    })
}

/// # Safety
/// `handle` must be a live client handle. Non-null strings must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_read_json(
    handle: *mut WardrobeCClient,
    filter_json: *const c_char,
    options_json: *const c_char,
) -> *mut c_char {
    json_result(|| {
        let handle = unsafe { live_handle(handle) }?;
        let filter = unsafe { optional_filter_json(filter_json) }?;
        let options = unsafe { optional_options_json(options_json) }?;
        handle
            .client
            .execute_command(Command::Read { filter, options })
    })
}

/// # Safety
/// `handle` must be a live client handle. Non-null strings must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_delete_json(
    handle: *mut WardrobeCClient,
    filter_json: *const c_char,
    options_json: *const c_char,
) -> *mut c_char {
    json_result(|| {
        let handle = unsafe { live_handle(handle) }?;
        let filter = unsafe { optional_filter_json(filter_json) }?;
        let options = unsafe { optional_options_json(options_json) }?;
        handle
            .client
            .execute_command(Command::Delete { filter, options })
    })
}

/// # Safety
/// `handle` must be a live client handle. Non-null strings must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_inspect_json(
    handle: *mut WardrobeCClient,
    filter_json: *const c_char,
    options_json: *const c_char,
) -> *mut c_char {
    json_result(|| {
        let handle = unsafe { live_handle(handle) }?;
        let filter = unsafe { optional_filter_json(filter_json) }?;
        let options = unsafe { optional_options_json(options_json) }?;
        handle
            .client
            .execute_command(Command::Inspect { filter, options })
    })
}

/// # Safety
/// `handle` must be a live client handle. Non-null strings must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_count_json(
    handle: *mut WardrobeCClient,
    filter_json: *const c_char,
    options_json: *const c_char,
) -> *mut c_char {
    json_result(|| {
        let handle = unsafe { live_handle(handle) }?;
        let filter = unsafe { optional_filter_json(filter_json) }?;
        let options = unsafe { optional_options_json(options_json) }?;
        handle
            .client
            .execute_command(Command::Count { filter, options })
    })
}

fn parse_batch_commands(bytes: &[u8]) -> Result<Vec<Command>> {
    match wardrobe_embedded::normalize_payload_bytes(bytes)? {
        wardrobe_embedded::NormalizedPayload::Bson(mut document) => {
            if let Some(wardrobe_embedded::Bson::Document(batch_doc)) = document.remove("batch") {
                return match Command::from_bson_document({
                    let mut root = wardrobe_embedded::BsonDocument::new();
                    root.insert("batch", wardrobe_embedded::Bson::Document(batch_doc));
                    root
                })? {
                    Command::Batch { commands } => Ok(commands),
                    _ => unreachable!(),
                };
            }
            if let Some(wardrobe_embedded::Bson::Array(raw_commands)) = document.remove("commands")
            {
                let mut commands = Vec::with_capacity(raw_commands.len());
                for item in raw_commands {
                    let wardrobe_embedded::Bson::Document(doc) = item else {
                        return Err(Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "batch command entries must be BSON documents",
                        ));
                    };
                    commands.push(Command::from_bson_document(doc)?);
                }
                return Ok(commands);
            }
            Err(Error::new(
                std::io::ErrorKind::InvalidInput,
                "batch BSON payload must contain a 'commands' array",
            ))
        }
        wardrobe_embedded::NormalizedPayload::Json(value) => match value {
            serde_json::Value::Array(items) => {
                let mut commands = Vec::with_capacity(items.len());
                for item in items {
                    let doc_value = DocumentValue::from_json_value(item)?;
                    commands.push(Command::from_document_value(doc_value)?);
                }
                Ok(commands)
            }
            serde_json::Value::Object(mut map) => {
                if let Some(serde_json::Value::Array(items)) = map.remove("commands") {
                    let mut commands = Vec::with_capacity(items.len());
                    for item in items {
                        let doc_value = DocumentValue::from_json_value(item)?;
                        commands.push(Command::from_document_value(doc_value)?);
                    }
                    return Ok(commands);
                }
                let doc_value = DocumentValue::from_json_value(serde_json::Value::Object(map))?;
                match Command::from_document_value(doc_value)? {
                    Command::Batch { commands } => Ok(commands),
                    _ => Err(Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "batch payload must be a JSON array of commands or a batch command object",
                    )),
                }
            }
            _ => Err(Error::new(
                std::io::ErrorKind::InvalidInput,
                "batch payload must be a JSON array of commands",
            )),
        },
    }
}

/// # Safety
/// `handle` must be a live client handle. `commands_json` must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_batch_json(
    handle: *mut WardrobeCClient,
    commands_json: *const c_char,
) -> *mut c_char {
    json_result(|| {
        let handle = unsafe { live_handle(handle) }?;
        let text = unsafe { input(commands_json) }?;
        let commands = parse_batch_commands(text.as_bytes())?;
        handle.client.execute_command(Command::Batch { commands })
    })
}

/// # Safety
/// `handle` must be a live client handle. Non-null byte slices must be readable for
/// their declared lengths. Output pointers must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_batch(
    handle: *mut WardrobeCClient,
    commands: *const u8,
    commands_length: usize,
    out_result: *mut *mut u8,
    out_result_length: *mut usize,
    out_error: *mut *mut c_char,
) -> c_int {
    unsafe {
        bson_buffer_result(out_result, out_result_length, out_error, || {
            let handle = live_handle(handle)?;
            let bytes = required_bytes(commands, commands_length, "batch commands")?;
            let parsed = parse_batch_commands(bytes)?;
            handle
                .client
                .execute_command(Command::Batch { commands: parsed })?
                .to_bson_vec()
        })
    }
}

/// # Safety
/// `handle` must be a live client handle. A non-null `out_error` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_begin_transaction(
    handle: *mut WardrobeCClient,
    out_error: *mut *mut c_char,
) -> *mut c_char {
    if !out_error.is_null() {
        unsafe { out_error.write(ptr::null_mut()) };
    }
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<String> {
        let handle = unsafe { live_handle(handle) }?;
        match handle
            .client
            .execute_command(Command::BeginTransaction { scope: None })?
        {
            CommandResult::Transaction(tx) => Ok(tx.transaction_id),
            _ => Err(Error::new(
                std::io::ErrorKind::InvalidData,
                "Wardrobe returned an unexpected result for BeginTransaction",
            )),
        }
    }));
    match result {
        Ok(Ok(tx_id)) => owned_string(tx_id),
        Ok(Err(error)) => {
            if !out_error.is_null() {
                unsafe { out_error.write(error_json(error)) };
            }
            ptr::null_mut()
        }
        Err(_) => {
            if !out_error.is_null() {
                unsafe { out_error.write(error_json("Wardrobe client panicked")) };
            }
            ptr::null_mut()
        }
    }
}

/// # Safety
/// `handle` must be a live client handle. Non-null strings must be NUL-terminated UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_transaction_execute_json(
    handle: *mut WardrobeCClient,
    transaction_id: *const c_char,
    command_json: *const c_char,
) -> *mut c_char {
    json_result(|| {
        let handle = unsafe { live_handle(handle) }?;
        let tx_id = unsafe { input(transaction_id) }?.to_string();
        let command = parse_command(unsafe { input(command_json) }?)?;
        handle
            .client
            .execute_command(Command::ExecuteInTransaction {
                transaction_id: tx_id,
                command: Box::new(command),
            })
    })
}

/// # Safety
/// `handle` must be a live client handle. `transaction_id` must be NUL-terminated UTF-8.
/// `command_bson` must be readable for `command_length` bytes. Output pointers must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_transaction_execute_bson(
    handle: *mut WardrobeCClient,
    transaction_id: *const c_char,
    command_bson: *const u8,
    command_length: usize,
    out_result: *mut *mut u8,
    out_result_length: *mut usize,
    out_error: *mut *mut c_char,
) -> c_int {
    unsafe {
        bson_buffer_result(out_result, out_result_length, out_error, || {
            let handle = live_handle(handle)?;
            let tx_id = input(transaction_id)?.to_string();
            let bytes = required_bytes(command_bson, command_length, "command")?;
            let command = Command::from_bytes(bytes)?;
            handle
                .client
                .execute_command(Command::ExecuteInTransaction {
                    transaction_id: tx_id,
                    command: Box::new(command),
                })?
                .to_bson_vec()
        })
    }
}

fn transaction_status_call(
    handle: *mut WardrobeCClient,
    transaction_id: *const c_char,
    out_error: *mut *mut c_char,
    build_command: impl FnOnce(String) -> Command,
) -> c_int {
    if !out_error.is_null() {
        unsafe { out_error.write(ptr::null_mut()) };
    }
    let result = catch_unwind(AssertUnwindSafe(|| -> Result<()> {
        let handle = unsafe { live_handle(handle) }?;
        let tx_id = unsafe { input(transaction_id) }?.to_string();
        let _ = handle.client.execute_command(build_command(tx_id))?;
        Ok(())
    }));
    match result {
        Ok(Ok(())) => 1,
        Ok(Err(error)) => {
            if !out_error.is_null() {
                unsafe { out_error.write(error_json(error)) };
            }
            0
        }
        Err(_) => {
            if !out_error.is_null() {
                unsafe { out_error.write(error_json("Wardrobe client panicked")) };
            }
            0
        }
    }
}

/// # Safety
/// `handle` must be a live client handle. `transaction_id` must be NUL-terminated UTF-8.
/// A non-null `out_error` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_commit_transaction(
    handle: *mut WardrobeCClient,
    transaction_id: *const c_char,
    out_error: *mut *mut c_char,
) -> c_int {
    transaction_status_call(handle, transaction_id, out_error, |transaction_id| {
        Command::CommitTransaction { transaction_id }
    })
}

/// # Safety
/// `handle` must be a live client handle. `transaction_id` must be NUL-terminated UTF-8.
/// A non-null `out_error` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_rollback_transaction(
    handle: *mut WardrobeCClient,
    transaction_id: *const c_char,
    out_error: *mut *mut c_char,
) -> c_int {
    transaction_status_call(handle, transaction_id, out_error, |transaction_id| {
        Command::RollbackTransaction { transaction_id }
    })
}

/// # Safety
/// A non-null handle must be live and exclusively available for this call.
/// Close consumes it. Callers must discard all copies of the pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_close(handle: *mut WardrobeCClient) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !handle.is_null() {
            drop(unsafe { Box::from_raw(handle) });
        }
    }));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_close_checked(
    handle: *mut WardrobeCClient,
    out_error: *mut *mut c_char,
) -> c_int {
    if !out_error.is_null() {
        unsafe { out_error.write(ptr::null_mut()) };
    }
    if handle.is_null() {
        return 1;
    }

    let result = catch_unwind(AssertUnwindSafe(|| {
        let WardrobeCClient { client } = *unsafe { Box::from_raw(handle) };
        client.close_checked()
    }));
    let error = match result {
        Ok(Ok(())) => return 1,
        Ok(Err(error)) => error.to_string(),
        Err(_) => String::from("Wardrobe client panicked"),
    };
    if !out_error.is_null() {
        unsafe { out_error.write(error_json(error)) };
    }
    0
}

/// # Safety
/// A non-null pointer must reference a readable NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_duplicate_path(value: *const c_char) -> *mut c_char {
    catch_unwind(|| unsafe { input(value) }.map_or(ptr::null_mut(), |s| owned_string(s.to_owned())))
        .unwrap_or(ptr::null_mut())
}

/// # Safety
/// Non-null arguments must reference readable NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_relationship_command(
    drawer_name: *const c_char,
    field_name: *const c_char,
    target_drawer: *const c_char,
) -> *mut c_char {
    catch_unwind(|| -> Result<*mut c_char> {
        let command = Command::Alter(AlterRequest::relationship(
            unsafe { input(drawer_name) }?,
            unsafe { input(field_name) }?,
            unsafe { input(target_drawer) }?,
        ));
        Ok(owned_string(serde_json::to_string(&command)?))
    })
    .ok()
    .and_then(Result::ok)
    .unwrap_or(ptr::null_mut())
}

/// # Safety
/// A non-null target must reference a readable NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_status_wardrobes(target: *const c_char) -> WardrobeCStatus {
    let result = catch_unwind(|| {
        WardrobeClient::open(unsafe { input(target) }?)?
            .execute_command(Command::Status(StatusRequest::wardrobes().into_request()))
    });
    if let Ok(Ok(CommandResult::Status(serde_json::Value::Array(wardrobes)))) = result {
        WardrobeCStatus {
            ok: 1,
            wardrobe_count: wardrobes.len(),
        }
    } else {
        WardrobeCStatus {
            ok: 0,
            wardrobe_count: 0,
        }
    }
}

/// # Safety
/// Non-null arguments must reference readable NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wardrobe_execute_command(
    target: *const c_char,
    command_json: *const c_char,
) -> *mut c_char {
    let (Ok(target), Ok(command_json)) = (unsafe { input(target) }, unsafe { input(command_json) })
    else {
        return ptr::null_mut();
    };
    json_result(|| {
        let command = parse_command(command_json)?;
        WardrobeClient::open(target)?.execute_command(command)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temporary_storage_path(test_name: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!("wardrobe_c_{test_name}_{nonce}"))
    }

    #[test]
    fn client_handle_reuses_engine_and_owns_results_independently() {
        let root = temporary_storage_path("persistent");
        let target = CString::new(root.to_str().unwrap()).unwrap();
        let mut error = ptr::null_mut();
        unsafe {
            let handle = wardrobe_open(target.as_ptr(), 0, ptr::null(), &mut error);
            assert!(!handle.is_null());
            assert!(error.is_null());
            let blocked = wardrobe_open(target.as_ptr(), 0, ptr::null(), &mut error);
            assert!(blocked.is_null());
            assert!(!error.is_null());
            wardrobe_free_string(error);

            let invalid = wardrobe_execute(handle, c"{invalid".as_ptr());
            let json: serde_json::Value =
                serde_json::from_slice(CStr::from_ptr(invalid).to_bytes()).unwrap();
            assert!(
                json["error"]
                    .as_str()
                    .unwrap()
                    .contains("Failed to deserialize")
            );
            wardrobe_free_string(invalid);

            let status = c"{\"status\":\"Wardrobes\"}";
            let first = wardrobe_execute(handle, status.as_ptr());
            let second = wardrobe_execute(handle, status.as_ptr());
            wardrobe_close(handle);
            for result in [first, second] {
                assert_eq!(CStr::from_ptr(result).to_bytes(), br#"{"status":[]}"#);
                wardrobe_free_string(result);
            }
            let reader = wardrobe_open(target.as_ptr(), 1, ptr::null(), &mut error);
            assert!(!reader.is_null());
            assert!(error.is_null());
            wardrobe_close(reader);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn null_or_empty_bay_addresses_drawers_directly_in_a_wardrobe() {
        let root = temporary_storage_path("absent_bay");
        let target = CString::new(root.to_str().unwrap()).unwrap();
        let mut error = ptr::null_mut();
        unsafe {
            let handle = wardrobe_open(target.as_ptr(), 0, ptr::null(), &mut error);
            assert!(!handle.is_null());
            for command in [
                c"{\"create\":{\"Wardrobe\":{\"wardrobe_name\":\"garden\"}}}",
                c"{\"create\":{\"Drawer\":{\"wardrobe_name\":\"garden\",\"bay_name\":null,\"drawer_name\":\"flowers\"}}}",
                c"{\"create\":{\"Drawer\":{\"wardrobe_name\":\"garden\",\"bay_name\":\"\",\"drawer_name\":\"trees\"}}}",
                c"{\"upsert\":{\"payload\":{\"_id\":\"rose\"},\"filter\":{\"Drawer\":\"garden//flowers\"},\"options\":{}}}",
            ] {
                let response = wardrobe_execute(handle, command.as_ptr());
                let json: serde_json::Value =
                    serde_json::from_slice(CStr::from_ptr(response).to_bytes()).unwrap();
                assert!(json.get("error").is_none(), "{json}");
                wardrobe_free_string(response);
            }

            let status = wardrobe_execute(
                handle,
                c"{\"status\":{\"Drawers\":{\"wardrobe_name\":\"garden\",\"bay_name\":null}}}"
                    .as_ptr(),
            );
            let json: serde_json::Value =
                serde_json::from_slice(CStr::from_ptr(status).to_bytes()).unwrap();
            let names: Vec<&str> = json["status"]
                .as_array()
                .unwrap()
                .iter()
                .map(|drawer| drawer["name"].as_str().unwrap())
                .collect();
            assert_eq!(names, vec!["flowers", "trees"]);
            wardrobe_free_string(status);

            let bays = wardrobe_execute(
                handle,
                c"{\"status\":{\"Bays\":{\"wardrobe_name\":\"garden\"}}}".as_ptr(),
            );
            assert_eq!(CStr::from_ptr(bays).to_bytes(), br#"{"status":[]}"#);
            wardrobe_free_string(bays);
            wardrobe_close(handle);
        }
        assert!(root.join("garden").join("flowers.drw").is_file());
        assert!(root.join("garden").join("trees.drw").is_file());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn checked_close_finalizes_native_client_and_reports_invalid_wal() {
        let root = temporary_storage_path("checked_close");
        let target = CString::new(root.to_str().unwrap()).unwrap();
        let mut error = ptr::null_mut();
        unsafe {
            let writer = wardrobe_open(target.as_ptr(), 0, ptr::null(), &mut error);
            assert!(!writer.is_null());
            let command = c"{\"upsert\":{\"payload\":{\"_id\":\"one\"},\"filter\":{\"Drawer\":\"book\"},\"options\":{}}}";
            let response = wardrobe_execute(writer, command.as_ptr());
            let json: serde_json::Value =
                serde_json::from_slice(CStr::from_ptr(response).to_bytes()).unwrap();
            assert!(json.get("upsert").is_some(), "{json}");
            wardrobe_free_string(response);
            assert_eq!(wardrobe_close_checked(writer, &mut error), 1);
            assert!(error.is_null());

            let reader = wardrobe_open(target.as_ptr(), 1, ptr::null(), &mut error);
            assert!(!reader.is_null());
            assert_eq!(wardrobe_close_checked(reader, &mut error), 1);
            assert!(error.is_null());

            let writer = wardrobe_open(target.as_ptr(), 0, ptr::null(), &mut error);
            assert!(!writer.is_null());
            let wal = root.join(wardrobe_embedded::WAL_FILE_NAME);
            std::fs::write(&wal, b"WD").unwrap();
            assert_eq!(wardrobe_close_checked(writer, &mut error), 0);
            assert!(!error.is_null());
            wardrobe_free_string(error);
            assert_eq!(std::fs::read(wal).unwrap(), b"WD");
            let reader = wardrobe_open(target.as_ptr(), 1, ptr::null(), &mut error);
            assert!(reader.is_null());
            assert!(!CStr::from_ptr(error).to_string_lossy().contains("locked"));
            wardrobe_free_string(error);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn relationship_command_matches_the_canonical_command_contract() {
        unsafe {
            let drawer_name = CString::new("w/b/character").expect("drawer");
            let field_name = CString::new("item_map").expect("field");
            let target_drawer = CString::new("w/b/item").expect("target");

            let command_json = wardrobe_relationship_command(
                drawer_name.as_ptr(),
                field_name.as_ptr(),
                target_drawer.as_ptr(),
            );

            assert!(!command_json.is_null());
            let serialized = CStr::from_ptr(command_json).to_str().expect("utf-8");
            let command: Command = serde_json::from_str(serialized).expect("command");
            assert_eq!(
                command,
                Command::Alter(AlterRequest::relationship(
                    "w/b/character",
                    "item_map",
                    "w/b/item"
                ))
            );
            wardrobe_free_string(command_json);
        }
    }

    #[test]
    fn version_duplicate_and_null_inputs_follow_the_c_contract() {
        unsafe {
            let version = CStr::from_ptr(wardrobe_version())
                .to_str()
                .expect("version");
            assert_eq!(
                version,
                concat!("wardrobe-cabi-", env!("CARGO_PKG_VERSION"))
            );
            assert!(wardrobe_duplicate_path(ptr::null()).is_null());
            wardrobe_free_string(ptr::null_mut());

            let path = CString::new("./wardrobe").expect("path");
            let duplicate = wardrobe_duplicate_path(path.as_ptr());
            assert!(!duplicate.is_null());
            assert_eq!(
                CStr::from_ptr(duplicate).to_str().expect("utf-8"),
                "./wardrobe"
            );
            wardrobe_free_string(duplicate);

            let invalid_utf8 = [0xff_u8, 0];
            assert!(wardrobe_duplicate_path(invalid_utf8.as_ptr().cast()).is_null());
            assert_eq!(wardrobe_status_wardrobes(ptr::null()).ok, 0);
            assert!(wardrobe_execute_command(ptr::null(), ptr::null()).is_null());
        }
    }

    #[test]
    fn embedded_status_and_command_execution_return_c_owned_results() {
        unsafe {
            let storage_path = temporary_storage_path("execute");
            let target = CString::new(storage_path.to_string_lossy().as_bytes()).expect("target");

            let status = wardrobe_status_wardrobes(target.as_ptr());
            assert_eq!(status.ok, 1);
            assert_eq!(status.wardrobe_count, 0);

            let invalid_command = CString::new("{invalid").expect("command");
            let invalid_result =
                wardrobe_execute_command(target.as_ptr(), invalid_command.as_ptr());
            assert!(!invalid_result.is_null());
            assert!(
                CStr::from_ptr(invalid_result)
                    .to_str()
                    .expect("utf-8")
                    .contains("Failed to deserialize")
            );
            wardrobe_free_string(invalid_result);

            let command = Command::Status(StatusRequest::wardrobes().into_request());
            let command_json =
                CString::new(serde_json::to_string(&command).expect("serialize")).expect("command");
            let result = wardrobe_execute_command(target.as_ptr(), command_json.as_ptr());
            assert!(!result.is_null());
            let parsed: serde_json::Value =
                serde_json::from_str(CStr::from_ptr(result).to_str().expect("utf-8"))
                    .expect("result");
            assert!(parsed["status"].is_array());
            wardrobe_free_string(result);

            std::fs::remove_dir_all(storage_path).expect("storage cleanup");
        }
    }

    #[test]
    fn relationship_command_rejects_null_and_invalid_utf8_arguments() {
        unsafe {
            let drawer = CString::new("character").expect("drawer");
            let field = CString::new("item_map").expect("field");
            let target = CString::new("item").expect("target");
            let invalid_utf8 = [0xff_u8, 0];

            assert!(
                wardrobe_relationship_command(ptr::null(), field.as_ptr(), target.as_ptr())
                    .is_null()
            );
            assert!(
                wardrobe_relationship_command(
                    invalid_utf8.as_ptr().cast(),
                    field.as_ptr(),
                    target.as_ptr(),
                )
                .is_null()
            );
            assert!(
                wardrobe_relationship_command(
                    drawer.as_ptr(),
                    invalid_utf8.as_ptr().cast(),
                    target.as_ptr(),
                )
                .is_null()
            );
            assert!(
                wardrobe_relationship_command(
                    drawer.as_ptr(),
                    field.as_ptr(),
                    invalid_utf8.as_ptr().cast(),
                )
                .is_null()
            );
        }
    }

    #[test]
    fn issue_18_cabi_bson_round_trips_binary_cases_updates_deletes_and_large_payloads() {
        use wardrobe_embedded::{
            Binary, BinarySubtype, DocumentMap, DocumentValue, OperationFilter, OperationOptions,
            ReadResult,
        };

        let root = temporary_storage_path("issue_18_bson_roundtrip");
        let target = CString::new(root.to_str().unwrap()).unwrap();
        let mut open_error = ptr::null_mut();

        unsafe {
            let handle = wardrobe_open(target.as_ptr(), 0, ptr::null(), &mut open_error);
            assert!(!handle.is_null());
            assert!(open_error.is_null());

            let all_256: Vec<u8> = (0u8..=255u8).collect();
            let non_utf8 = vec![0x80, 0xFF, 0xFE, 0x00, 0xC3, 0x28];
            let large_size = 4 * 1024 * 1024;
            let mut large_blob = Vec::with_capacity(large_size);
            for idx in 0..large_size {
                large_blob.push(if idx % 257 == 0 {
                    0x00
                } else {
                    ((idx.wrapping_mul(29).wrapping_add(11)) & 0xFF) as u8
                });
            }

            let mut nested = DocumentMap::new();
            nested.insert(
                "nested_bin".to_string(),
                DocumentValue::binary_with_subtype(BinarySubtype::Md5, vec![0x42; 16]),
            );
            let mut doc_map = DocumentMap::new();
            doc_map.insert("_id".to_string(), DocumentValue::String("@resource:asset_1".to_string()));
            doc_map.insert("name".to_string(), DocumentValue::String("albedo.ktx2".to_string()));
            doc_map.insert("empty_bin".to_string(), DocumentValue::binary(Vec::new()));
            doc_map.insert("one_byte".to_string(), DocumentValue::binary(vec![0x7F]));
            doc_map.insert(
                "embedded_zeroes".to_string(),
                DocumentValue::binary(vec![0x00, 0x01, 0x00, 0x02, 0x00]),
            );
            doc_map.insert("all_256".to_string(), DocumentValue::binary(all_256.clone()));
            doc_map.insert("non_utf8".to_string(), DocumentValue::binary(non_utf8.clone()));
            doc_map.insert(
                "custom_sub".to_string(),
                DocumentValue::binary_with_subtype(BinarySubtype::UserDefined(0x80), vec![9, 0, 8]),
            );
            doc_map.insert(
                "bin_array".to_string(),
                DocumentValue::Array(vec![
                    DocumentValue::binary(vec![0x00, 0xFF]),
                    DocumentValue::Int64(7),
                ]),
            );
            doc_map.insert(
                "int_array".to_string(),
                DocumentValue::Array(vec![
                    DocumentValue::Int64(0),
                    DocumentValue::Int64(1),
                    DocumentValue::Int64(2),
                ]),
            );
            doc_map.insert("nested".to_string(), DocumentValue::Object(nested));
            doc_map.insert("large_blob".to_string(), DocumentValue::binary(large_blob.clone()));

            let upsert_cmd = Command::Upsert {
                payload: DocumentValue::Object(doc_map),
                filter: OperationFilter::drawer("resource"),
                options: OperationOptions::default(),
            };
            let upsert_bson = upsert_cmd.to_bson_vec().expect("upsert bson");
            let mut result_ptr = ptr::null_mut();
            let mut result_len = 0usize;
            let mut err_ptr = ptr::null_mut();
            let ok = wardrobe_execute_bson(
                handle,
                upsert_bson.as_ptr(),
                upsert_bson.len(),
                &mut result_ptr,
                &mut result_len,
                &mut err_ptr,
            );
            assert_eq!(ok, 1);
            assert!(err_ptr.is_null());
            assert!(!result_ptr.is_null());
            assert!(result_len > 0);
            let parsed_upsert = CommandResult::from_bson_slice(std::slice::from_raw_parts(
                result_ptr,
                result_len,
            ))
            .expect("upsert result bson");
            assert!(matches!(parsed_upsert, CommandResult::Upsert(_)));
            wardrobe_free_bytes(result_ptr, result_len);

            let read_bson = Command::Read {
                filter: OperationFilter::pointer("@resource:asset_1"),
                options: OperationOptions::default(),
            }
            .to_bson_vec()
            .expect("read bson");
            let mut read_ptr = ptr::null_mut();
            let mut read_len = 0usize;
            assert_eq!(
                wardrobe_execute_bson(
                    handle,
                    read_bson.as_ptr(),
                    read_bson.len(),
                    &mut read_ptr,
                    &mut read_len,
                    &mut err_ptr,
                ),
                1
            );
            assert!(err_ptr.is_null());
            let read_res =
                CommandResult::from_bson_slice(std::slice::from_raw_parts(read_ptr, read_len))
                    .expect("read result bson");
            let CommandResult::Read(ReadResult::Record(Some(rec))) = read_res else {
                panic!("expected record");
            };
            assert_eq!(rec["name"], "albedo.ktx2");
            assert_eq!(rec["empty_bin"].as_binary().expect("empty").bytes, Vec::<u8>::new());
            assert_eq!(rec["one_byte"].as_binary().expect("one").bytes, vec![0x7F]);
            assert_eq!(
                rec["embedded_zeroes"].as_binary().expect("zeroes").bytes,
                vec![0x00, 0x01, 0x00, 0x02, 0x00]
            );
            assert_eq!(rec["all_256"].as_binary().expect("all_256").bytes, all_256);
            assert_eq!(rec["non_utf8"].as_binary().expect("non_utf8").bytes, non_utf8);
            assert_eq!(
                rec["custom_sub"].as_binary().expect("custom"),
                &Binary {
                    subtype: BinarySubtype::UserDefined(0x80),
                    bytes: vec![9, 0, 8],
                }
            );
            assert_eq!(
                rec["bin_array"][0].as_binary().expect("array bin").bytes,
                vec![0x00, 0xFF]
            );
            assert!(rec["int_array"].is_array());
            assert!(!rec["int_array"].is_binary());
            assert_eq!(
                rec["nested"]["nested_bin"].as_binary().expect("nested bin"),
                &Binary {
                    subtype: BinarySubtype::Md5,
                    bytes: vec![0x42; 16],
                }
            );
            assert_eq!(rec["large_blob"].as_binary().expect("large").bytes, large_blob);

            let mut update_map = DocumentMap::new();
            update_map.insert(
                "one_byte".to_string(),
                DocumentValue::binary(vec![0xFE, 0x00, 0xAA]),
            );
            let update_bson = Command::Upsert {
                payload: DocumentValue::Object(update_map),
                filter: OperationFilter::query_in("resource", serde_json::json!({"name": "albedo.ktx2"})),
                options: OperationOptions::default(),
            }
            .to_bson_vec()
            .expect("update bson");
            let mut upd_ptr = ptr::null_mut();
            let mut upd_len = 0usize;
            assert_eq!(
                wardrobe_execute_bson(
                    handle,
                    update_bson.as_ptr(),
                    update_bson.len(),
                    &mut upd_ptr,
                    &mut upd_len,
                    &mut err_ptr,
                ),
                1
            );
            wardrobe_free_bytes(upd_ptr, upd_len);

            let json_count = wardrobe_execute(
                handle,
                c"{\"count\":{\"filter\":{\"Drawer\":\"resource\"},\"options\":{}}}".as_ptr(),
            );
            assert_eq!(CStr::from_ptr(json_count).to_bytes(), br#"{"count":1}"#);
            wardrobe_free_string(json_count);

            wardrobe_close(handle);

            let detached =
                CommandResult::from_bson_slice(std::slice::from_raw_parts(read_ptr, read_len))
                    .expect("result buffer must outlive closed client handle");
            assert!(matches!(detached, CommandResult::Read(ReadResult::Record(Some(_)))));
            wardrobe_free_bytes(read_ptr, read_len);

            let ro_handle = wardrobe_open(target.as_ptr(), 1, ptr::null(), &mut open_error);
            assert!(!ro_handle.is_null());
            assert!(open_error.is_null());
            let mut ro_ptr = ptr::null_mut();
            let mut ro_len = 0usize;
            assert_eq!(
                wardrobe_execute_bson(
                    ro_handle,
                    read_bson.as_ptr(),
                    read_bson.len(),
                    &mut ro_ptr,
                    &mut ro_len,
                    &mut err_ptr,
                ),
                1
            );
            let ro_res =
                CommandResult::from_bson_slice(std::slice::from_raw_parts(ro_ptr, ro_len))
                    .expect("ro read bson");
            let CommandResult::Read(ReadResult::Record(Some(ro_rec))) = ro_res else {
                panic!("expected record");
            };
            assert_eq!(
                ro_rec["one_byte"].as_binary().expect("updated").bytes,
                vec![0xFE, 0x00, 0xAA]
            );
            wardrobe_free_bytes(ro_ptr, ro_len);

            assert_eq!(
                wardrobe_execute_bson(
                    ro_handle,
                    update_bson.as_ptr(),
                    update_bson.len(),
                    &mut ro_ptr,
                    &mut ro_len,
                    &mut err_ptr,
                ),
                0
            );
            assert!(ro_ptr.is_null());
            assert_eq!(ro_len, 0);
            assert!(!err_ptr.is_null());
            assert!(
                CStr::from_ptr(err_ptr)
                    .to_str()
                    .unwrap()
                    .contains("ReadOnly")
            );
            wardrobe_free_string(err_ptr);
            wardrobe_close(ro_handle);

            let rw_handle = wardrobe_open(target.as_ptr(), 0, ptr::null(), &mut open_error);
            assert!(!rw_handle.is_null());
            let del_bson = Command::Delete {
                filter: OperationFilter::pointer("@resource:asset_1"),
                options: OperationOptions::default(),
            }
            .to_bson_vec()
            .expect("delete bson");
            let mut del_ptr = ptr::null_mut();
            let mut del_len = 0usize;
            assert_eq!(
                wardrobe_execute_bson(
                    rw_handle,
                    del_bson.as_ptr(),
                    del_bson.len(),
                    &mut del_ptr,
                    &mut del_len,
                    &mut err_ptr,
                ),
                1
            );
            wardrobe_free_bytes(del_ptr, del_len);
            wardrobe_close(rw_handle);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn issue_18_cabi_bson_handles_errors_and_invalid_arguments_safely() {
        let root = temporary_storage_path("issue_18_bson_errors");
        let target = CString::new(root.to_str().unwrap()).unwrap();
        let mut open_error = ptr::null_mut();

        unsafe {
            wardrobe_free_bytes(ptr::null_mut(), 0);
            wardrobe_free_bytes(ptr::null_mut(), 32);

            let mut out_ptr = ptr::null_mut();
            let mut out_len = 99usize;
            let mut err_ptr = ptr::null_mut();
            let sample = [0x05u8, 0x00, 0x00, 0x00, 0x00];

            assert_eq!(
                wardrobe_execute_bson(
                    ptr::null_mut(),
                    sample.as_ptr(),
                    sample.len(),
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                0
            );
            assert!(out_ptr.is_null());
            assert_eq!(out_len, 0);
            assert!(!err_ptr.is_null());
            assert!(CStr::from_ptr(err_ptr).to_str().unwrap().contains("handle"));
            wardrobe_free_string(err_ptr);

            let handle = wardrobe_open(target.as_ptr(), 0, ptr::null(), &mut open_error);
            assert!(!handle.is_null());

            assert_eq!(
                wardrobe_execute_bson(
                    handle,
                    ptr::null(),
                    sample.len(),
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                0
            );
            assert!(!err_ptr.is_null());
            wardrobe_free_string(err_ptr);

            assert_eq!(
                wardrobe_execute_bson(
                    handle,
                    sample.as_ptr(),
                    0,
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                0
            );
            assert!(!err_ptr.is_null());
            wardrobe_free_string(err_ptr);

            assert_eq!(
                wardrobe_execute_bson(
                    handle,
                    sample.as_ptr(),
                    usize::MAX,
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                0
            );
            assert!(!err_ptr.is_null());
            wardrobe_free_string(err_ptr);

            assert_eq!(
                wardrobe_execute_bson(
                    handle,
                    sample.as_ptr(),
                    sample.len(),
                    ptr::null_mut(),
                    &mut out_len,
                    &mut err_ptr,
                ),
                0
            );
            assert!(!err_ptr.is_null());
            wardrobe_free_string(err_ptr);

            let truncated = [0x10u8, 0x00, 0x00];
            assert_eq!(
                wardrobe_execute_bson(
                    handle,
                    truncated.as_ptr(),
                    truncated.len(),
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                0
            );
            assert!(!err_ptr.is_null());
            wardrobe_free_string(err_ptr);

            assert_eq!(
                wardrobe_execute_bson(
                    handle,
                    sample.as_ptr(),
                    sample.len(),
                    &mut out_ptr,
                    &mut out_len,
                    ptr::null_mut(),
                ),
                0
            );
            assert!(out_ptr.is_null());
            assert_eq!(out_len, 0);

            wardrobe_close(handle);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cabi_auto_detects_123_byte_bson_extjson_and_json_and_exposes_json_wrappers() {
        use wardrobe_embedded::bson::{Binary, doc, spec::BinarySubtype};
        use wardrobe_embedded::{CommandResult, ReadResult};

        let root = temporary_storage_path("dual_bson_json_cabi");
        let target = CString::new(root.to_str().unwrap()).unwrap();
        let mut open_error = ptr::null_mut();

        unsafe {
            let handle = wardrobe_open(target.as_ptr(), 0, ptr::null(), &mut open_error);
            assert!(!handle.is_null());
            assert!(open_error.is_null());

            let mut doc_123 = doc! {
                "_id": "c-bson",
                "tag": "parity",
                "n": 7_i64,
                "blob": Binary {
                    subtype: BinarySubtype::Generic,
                    bytes: vec![0x00, 0x7B, 0xFF],
                },
                "pad": "",
            };
            let mut base_bytes = Vec::new();
            doc_123.to_writer(&mut base_bytes).unwrap();
            let pad = "q".repeat(123 - base_bytes.len());
            doc_123.insert("pad", pad.clone());
            let mut bson_123 = Vec::new();
            doc_123.to_writer(&mut bson_123).unwrap();
            assert_eq!(bson_123.len(), 123);
            assert_eq!(bson_123[0], 0x7B);

            let mut filter_bson = Vec::new();
            doc! { "Drawer": "items" }.to_writer(&mut filter_bson).unwrap();

            let mut out_ptr = ptr::null_mut();
            let mut out_len = 0usize;
            let mut err_ptr = ptr::null_mut();

            assert_eq!(
                wardrobe_upsert(
                    handle,
                    bson_123.as_ptr(),
                    bson_123.len(),
                    filter_bson.as_ptr(),
                    filter_bson.len(),
                    ptr::null(),
                    0,
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                1
            );
            assert!(err_ptr.is_null());
            let upsert_bson_res =
                CommandResult::from_bson_slice(std::slice::from_raw_parts(out_ptr, out_len))
                    .unwrap();
            assert!(matches!(upsert_bson_res, CommandResult::Upsert(_)));
            wardrobe_free_bytes(out_ptr, out_len);

            let mut ext_json_bytes = vec![0xEF, 0xBB, 0xBF, b' '];
            ext_json_bytes.extend_from_slice(
                serde_json::to_vec(&serde_json::json!({
                    "_id": "c-ext",
                    "tag": "parity",
                    "n": { "$numberLong": "7" },
                    "blob": { "$binary": { "base64": "AHv/", "subType": "00" } },
                    "pad": pad,
                }))
                .unwrap()
                .as_slice(),
            );
            let filter_json_bytes = br#"{"Drawer":"items"}"#;
            assert_eq!(
                wardrobe_upsert(
                    handle,
                    ext_json_bytes.as_ptr(),
                    ext_json_bytes.len(),
                    filter_json_bytes.as_ptr(),
                    filter_json_bytes.len(),
                    ptr::null(),
                    0,
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                1
            );
            assert!(err_ptr.is_null());
            wardrobe_free_bytes(out_ptr, out_len);

            let std_json_payload = CString::new(
                serde_json::to_string(&serde_json::json!({
                    "_id": "c-std",
                    "tag": "parity",
                    "n": 7,
                    "blob": { "$binary": { "base64": "AHv/", "subType": "00" } },
                    "pad": pad,
                }))
                .unwrap(),
            )
            .unwrap();
            let drawer_cstr = CString::new("items").unwrap();
            let upsert_json_out = wardrobe_upsert_json(
                handle,
                std_json_payload.as_ptr(),
                drawer_cstr.as_ptr(),
                ptr::null(),
            );
            let upsert_json_val: serde_json::Value =
                serde_json::from_slice(CStr::from_ptr(upsert_json_out).to_bytes()).unwrap();
            assert!(upsert_json_val.get("upsert").is_some(), "{upsert_json_val}");
            wardrobe_free_string(upsert_json_out);

            let mut query_bson = Vec::new();
            doc! {
                "Many": [
                    { "Drawer": "items" },
                    { "Query": { "tag": "parity", "n": 7_i64 } }
                ]
            }
            .to_writer(&mut query_bson)
            .unwrap();
            let query_json_bytes =
                br#"[{"Drawer":"items"},{"Query":{"tag":"parity","n":{"$numberInt":"7"}}}]"#;
            let query_cstr =
                CString::new(r#"["items", {"tag": "parity", "n": 7}]"#).unwrap();

            assert_eq!(
                wardrobe_count(
                    handle,
                    query_bson.as_ptr(),
                    query_bson.len(),
                    ptr::null(),
                    0,
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                1
            );
            assert_eq!(
                CommandResult::from_bson_slice(std::slice::from_raw_parts(out_ptr, out_len))
                    .unwrap(),
                CommandResult::Count(3)
            );
            wardrobe_free_bytes(out_ptr, out_len);

            assert_eq!(
                wardrobe_count(
                    handle,
                    query_json_bytes.as_ptr(),
                    query_json_bytes.len(),
                    ptr::null(),
                    0,
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                1
            );
            assert_eq!(
                CommandResult::from_bson_slice(std::slice::from_raw_parts(out_ptr, out_len))
                    .unwrap(),
                CommandResult::Count(3)
            );
            wardrobe_free_bytes(out_ptr, out_len);

            let count_json_out = wardrobe_count_json(handle, query_cstr.as_ptr(), ptr::null());
            assert_eq!(CStr::from_ptr(count_json_out).to_bytes(), br#"{"count":3}"#);
            wardrobe_free_string(count_json_out);

            assert_eq!(
                wardrobe_read(
                    handle,
                    query_bson.as_ptr(),
                    query_bson.len(),
                    ptr::null(),
                    0,
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                1
            );
            let read_bson_res =
                CommandResult::from_bson_slice(std::slice::from_raw_parts(out_ptr, out_len))
                    .unwrap();
            wardrobe_free_bytes(out_ptr, out_len);

            let read_json_out = wardrobe_read_json(handle, query_cstr.as_ptr(), ptr::null());
            let read_json_res =
                CommandResult::from_bytes(CStr::from_ptr(read_json_out).to_bytes()).unwrap();
            wardrobe_free_string(read_json_out);
            assert_eq!(read_bson_res, read_json_res);
            let CommandResult::Read(ReadResult::Records(recs)) = read_bson_res else {
                panic!("expected records");
            };
            assert_eq!(recs.len(), 3);
            for rec in recs {
                assert_eq!(rec["blob"].as_binary().unwrap().bytes, vec![0x00, 0x7B, 0xFF]);
            }

            assert_eq!(
                wardrobe_inspect(
                    handle,
                    filter_bson.as_ptr(),
                    filter_bson.len(),
                    ptr::null(),
                    0,
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                1
            );
            let inspect_bson_res =
                CommandResult::from_bson_slice(std::slice::from_raw_parts(out_ptr, out_len))
                    .unwrap();
            wardrobe_free_bytes(out_ptr, out_len);

            let inspect_json_out =
                wardrobe_inspect_json(handle, drawer_cstr.as_ptr(), ptr::null());
            let inspect_json_res =
                CommandResult::from_bytes(CStr::from_ptr(inspect_json_out).to_bytes()).unwrap();
            wardrobe_free_string(inspect_json_out);
            assert_eq!(inspect_bson_res, inspect_json_res);

            let exec_json_cmd =
                c"{\"count\":{\"filter\":{\"Drawer\":\"items\"},\"options\":{}}}";
            let exec_json_out = wardrobe_execute_json(handle, exec_json_cmd.as_ptr());
            assert_eq!(CStr::from_ptr(exec_json_out).to_bytes(), br#"{"count":3}"#);
            wardrobe_free_string(exec_json_out);

            assert_eq!(
                wardrobe_execute_bson(
                    handle,
                    exec_json_cmd.to_bytes().as_ptr(),
                    exec_json_cmd.to_bytes().len(),
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                1
            );
            assert_eq!(
                CommandResult::from_bson_slice(std::slice::from_raw_parts(out_ptr, out_len))
                    .unwrap(),
                CommandResult::Count(3)
            );
            wardrobe_free_bytes(out_ptr, out_len);

            let mut del_bson = Vec::new();
            doc! { "Pointer": "@items:c-bson" }
                .to_writer(&mut del_bson)
                .unwrap();
            assert_eq!(
                wardrobe_delete(
                    handle,
                    del_bson.as_ptr(),
                    del_bson.len(),
                    ptr::null(),
                    0,
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                1
            );
            wardrobe_free_bytes(out_ptr, out_len);

            let del_json_out = wardrobe_delete_json(handle, c"@items:c-ext".as_ptr(), ptr::null());
            assert_eq!(CStr::from_ptr(del_json_out).to_bytes(), br#"{"delete":{"deleted":1}}"#);
            wardrobe_free_string(del_json_out);

            let bad = b"not-bson-or-json";
            assert_eq!(
                wardrobe_upsert(
                    handle,
                    bad.as_ptr(),
                    bad.len(),
                    filter_bson.as_ptr(),
                    filter_bson.len(),
                    ptr::null(),
                    0,
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                0
            );
            assert!(!err_ptr.is_null());
            wardrobe_free_string(err_ptr);

            wardrobe_close(handle);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn issue_32_c_api_supports_atomic_batches_and_interactive_transactions() {
        use wardrobe_embedded::bson::doc;

        let root = temporary_storage_path("issue_32_c_tx");
        let target = CString::new(root.to_str().unwrap()).unwrap();
        let mut open_error = ptr::null_mut();

        unsafe {
            let handle = wardrobe_open(target.as_ptr(), 0, ptr::null(), &mut open_error);
            assert!(!handle.is_null());
            assert!(open_error.is_null());

            let batch_json = CString::new(
                r#"[
                    {"upsert":{"payload":{"_id":"u1","name":"Ada"},"filter":{"Drawer":"users"},"options":{}}},
                    {"count":{"filter":{"Drawer":"users"},"options":{}}}
                ]"#,
            )
            .unwrap();
            let batch_out = wardrobe_batch_json(handle, batch_json.as_ptr());
            assert!(!batch_out.is_null());
            let batch_str = CStr::from_ptr(batch_out).to_str().unwrap().to_string();
            wardrobe_free_string(batch_out);
            let parsed_batch: serde_json::Value = serde_json::from_str(&batch_str).unwrap();
            assert_eq!(parsed_batch["batch"]["results"][1]["count"], 1);

            let mut batch_bson = Vec::new();
            doc! {
                "commands": [
                    {
                        "upsert": {
                            "payload": { "_id": "u2", "name": "Grace" },
                            "filter": { "Drawer": "users" },
                            "options": {}
                        }
                    },
                    {
                        "count": {
                            "filter": { "Drawer": "users" },
                            "options": {}
                        }
                    }
                ]
            }
            .to_writer(&mut batch_bson)
            .unwrap();

            let mut out_ptr = ptr::null_mut();
            let mut out_len = 0usize;
            let mut err_ptr = ptr::null_mut();
            assert_eq!(
                wardrobe_batch(
                    handle,
                    batch_bson.as_ptr(),
                    batch_bson.len(),
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                1
            );
            assert!(err_ptr.is_null());
            let slice = std::slice::from_raw_parts(out_ptr, out_len);
            let decoded = CommandResult::from_bson_slice(slice).unwrap();
            let CommandResult::Batch(b) = decoded else {
                panic!("expected Batch result");
            };
            assert_eq!(b.results[1], CommandResult::Count(2));
            wardrobe_free_bytes(out_ptr, out_len);

            let tx_id_ptr = wardrobe_begin_transaction(handle, &mut err_ptr);
            assert!(!tx_id_ptr.is_null());
            assert!(err_ptr.is_null());

            let tx_upsert = CString::new(
                r#"{"upsert":{"payload":{"_id":"u3","name":"Linus"},"filter":{"Drawer":"users"},"options":{}}}"#,
            )
            .unwrap();
            let tx_res = wardrobe_transaction_execute_json(handle, tx_id_ptr, tx_upsert.as_ptr());
            assert!(!tx_res.is_null());
            wardrobe_free_string(tx_res);

            let count_outside = wardrobe_count_json(handle, c"users".as_ptr(), ptr::null());
            assert_eq!(CStr::from_ptr(count_outside).to_str().unwrap(), r#"{"count":2}"#);
            wardrobe_free_string(count_outside);

            let count_cmd_bson = Command::Count {
                filter: OperationFilter::drawer("users"),
                options: OperationOptions::default(),
            }
            .to_bson_vec()
            .unwrap();
            assert_eq!(
                wardrobe_transaction_execute_bson(
                    handle,
                    tx_id_ptr,
                    count_cmd_bson.as_ptr(),
                    count_cmd_bson.len(),
                    &mut out_ptr,
                    &mut out_len,
                    &mut err_ptr,
                ),
                1
            );
            let tx_count =
                CommandResult::from_bson_slice(std::slice::from_raw_parts(out_ptr, out_len))
                    .unwrap();
            assert_eq!(tx_count, CommandResult::Count(3));
            wardrobe_free_bytes(out_ptr, out_len);

            assert_eq!(wardrobe_commit_transaction(handle, tx_id_ptr, &mut err_ptr), 1);
            assert!(err_ptr.is_null());
            wardrobe_free_string(tx_id_ptr);

            let count_after = wardrobe_count_json(handle, c"users".as_ptr(), ptr::null());
            assert_eq!(CStr::from_ptr(count_after).to_str().unwrap(), r#"{"count":3}"#);
            wardrobe_free_string(count_after);

            let tx2_id_ptr = wardrobe_begin_transaction(handle, &mut err_ptr);
            assert!(!tx2_id_ptr.is_null());
            let tx2_upsert = CString::new(
                r#"{"upsert":{"payload":{"_id":"u4","name":"Discard"},"filter":{"Drawer":"users"},"options":{}}}"#,
            )
            .unwrap();
            let tx2_res =
                wardrobe_transaction_execute_json(handle, tx2_id_ptr, tx2_upsert.as_ptr());
            wardrobe_free_string(tx2_res);
            assert_eq!(
                wardrobe_rollback_transaction(handle, tx2_id_ptr, &mut err_ptr),
                1
            );
            wardrobe_free_string(tx2_id_ptr);

            let count_after_rb = wardrobe_count_json(handle, c"users".as_ptr(), ptr::null());
            assert_eq!(
                CStr::from_ptr(count_after_rb).to_str().unwrap(),
                r#"{"count":3}"#
            );
            wardrobe_free_string(count_after_rb);

            wardrobe_close(handle);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn wardrobe_open_with_pool_rejects_invalid_limits() {
        let mut error = ptr::null_mut();
        unsafe {
            let handle = wardrobe_open_with_pool(
                c"wardrobe://127.0.0.1:1".as_ptr(),
                0,
                ptr::null(),
                0,
                1000,
                1000,
                &mut error,
            );
            assert!(handle.is_null());
            assert!(!error.is_null());
            let message = CStr::from_ptr(error).to_str().unwrap().to_string();
            wardrobe_free_string(error);
            assert!(message.contains("max_connections"));
        }
    }

    #[test]
    fn wardrobe_open_with_pool_reuses_remote_connections() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let accepts = std::sync::Arc::new(AtomicUsize::new(0));
        let accepts_clone = std::sync::Arc::clone(&accepts);
        let server = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
            let mut stream = None;
            while std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((accepted, _)) => {
                        accepts_clone.fetch_add(1, Ordering::SeqCst);
                        stream = Some(accepted);
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            let mut stream = stream.expect("client should connect");
            stream.set_nonblocking(false).unwrap();
            for _ in 0..2 {
                let mut header = [0u8; 7];
                stream.read_exact(&mut header).unwrap();
                let length = u32::from_be_bytes(header[3..7].try_into().unwrap()) as usize;
                let mut payload = vec![0u8; length];
                stream.read_exact(&mut payload).unwrap();
                let body = br#"{"count":1}"#;
                let mut response = Vec::from(*b"WD");
                response.push(0x02);
                response.extend_from_slice(&(body.len() as u32).to_be_bytes());
                response.extend_from_slice(body);
                stream.write_all(&response).unwrap();
            }
        });

        let target = CString::new(format!("wardrobe://{address}")).unwrap();
        let command = c"{\"count\":{\"filter\":{\"Drawer\":\"books\"},\"options\":{}}}";
        unsafe {
            let mut error = ptr::null_mut();
            let handle = wardrobe_open_with_pool(
                target.as_ptr(),
                0,
                ptr::null(),
                1,
                2000,
                2000,
                &mut error,
            );
            assert!(!handle.is_null(), "pool open should succeed");
            assert!(error.is_null());
            for _ in 0..2 {
                let result = wardrobe_execute(handle, command.as_ptr());
                assert!(!result.is_null());
                let json: serde_json::Value =
                    serde_json::from_slice(CStr::from_ptr(result).to_bytes()).unwrap();
                wardrobe_free_string(result);
                assert_eq!(json["count"], 1);
            }
            wardrobe_close(handle);
        }
        server.join().unwrap();
        assert_eq!(accepts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn wardrobe_open_remote_read_only_rejects_writes_before_dispatch() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let dispatched = std::sync::Arc::new(AtomicUsize::new(0));
        let dispatched_clone = std::sync::Arc::clone(&dispatched);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(4)))
                .unwrap();
            let mut header = [0u8; 7];
            stream.read_exact(&mut header).unwrap();
            dispatched_clone.fetch_add(1, Ordering::SeqCst);
            let length = u32::from_be_bytes(header[3..7].try_into().unwrap()) as usize;
            let mut payload = vec![0u8; length];
            stream.read_exact(&mut payload).unwrap();
            let body = br#"{"count":1}"#;
            let mut response = Vec::from(*b"WD");
            response.push(0x02);
            response.extend_from_slice(&(body.len() as u32).to_be_bytes());
            response.extend_from_slice(body);
            stream.write_all(&response).unwrap();
            let _ = stream.read(&mut [0]);
        });

        let target = CString::new(format!("wardrobe://{address}")).unwrap();
        let count = c"{\"count\":{\"filter\":{\"Drawer\":\"books\"},\"options\":{}}}";
        let delete = c"{\"delete\":{\"filter\":{\"Drawer\":\"books\"},\"options\":{}}}";
        unsafe {
            let mut error = ptr::null_mut();
            let handle = wardrobe_open(target.as_ptr(), 1, ptr::null(), &mut error);
            assert!(!handle.is_null(), "remote read-only open should succeed");
            let result = wardrobe_execute(handle, count.as_ptr());
            assert!(!result.is_null());
            wardrobe_free_string(result);
            let rejected = wardrobe_execute(handle, delete.as_ptr());
            assert!(!rejected.is_null());
            let json: serde_json::Value =
                serde_json::from_slice(CStr::from_ptr(rejected).to_bytes()).unwrap();
            wardrobe_free_string(rejected);
            assert!(json.get("error").is_some(), "{json}");
            assert!(json["error"].as_str().unwrap().contains("ReadOnly"));
            wardrobe_close(handle);
        }
        server.join().unwrap();
        assert_eq!(dispatched.load(Ordering::SeqCst), 1);
    }
}
