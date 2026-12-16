//! Transport for the connection-owned DuckDB service. A request can supply
//! only a registered name and a bounded batch of nullable signed integers.
use constant_time_eq::constant_time_eq;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    header::{AUTHORIZATION, CONTENT_TYPE},
    server::conn::http1,
    service::service_fn,
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::json;
use std::{
    convert::Infallible,
    ffi::{c_char, c_void, CString},
    net::Ipv4Addr,
    panic::catch_unwind,
    thread::{self, JoinHandle},
    time::Duration,
};
use tokio::{net::TcpListener, runtime::Builder, sync::oneshot, time::timeout};

const MAX_BYTES: usize = 32 * 1024;
const MAX_VALUES: usize = 1024;

#[repr(C)]
pub struct LoomHttpEndpoint {
    pub port: u16,
    pub token: [u8; 64],
}

pub struct LoomHttp {
    shutdown: oneshot::Sender<()>,
    worker: JoinHandle<()>,
}

pub type LoomInvoke = unsafe extern "C" fn(
    context: *mut c_void,
    name: *const c_char,
    input: *mut i64,
    output: *mut i64,
    count: usize,
) -> i32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    values: Vec<Option<i64>>,
}

type Reply = Response<Full<Bytes>>;

fn reply(status: StatusCode, data: serde_json::Value) -> Reply {
    let mut response = Response::new(Full::new(Bytes::from(data.to_string())));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, "application/json".parse().unwrap());
    response
}

fn error(status: StatusCode, code: &str) -> Reply {
    reply(status, json!({"error": code}))
}

async fn handle(req: Request<Incoming>, token: &[u8], invoke: LoomInvoke, context: usize) -> Reply {
    let mut headers = req.headers().get_all(AUTHORIZATION).iter();
    let authorized = headers
        .next()
        .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "))
        .is_some_and(|v| constant_time_eq(v, token));
    if !authorized || headers.next().is_some() {
        return error(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    if req.method() != Method::POST {
        return error(StatusCode::METHOD_NOT_ALLOWED, "post_required");
    }
    let Some(name) = req.uri().path().strip_prefix("/v1/invoke/") else {
        return error(StatusCode::NOT_FOUND, "unknown_service");
    };
    if req.uri().query().is_some()
        || name.is_empty()
        || name.len() > 64
        || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return error(StatusCode::BAD_REQUEST, "invalid_route");
    }
    let name = CString::new(name).expect("ASCII identifier");
    let Ok(body) = Limited::new(req.into_body(), MAX_BYTES).collect().await else {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "body_limit");
    };
    let bytes = body.to_bytes();
    // Serde structs also accept positional arrays. Only allow a JSON object.
    if bytes.iter().find(|c| !c.is_ascii_whitespace()) != Some(&b'{') {
        return error(StatusCode::BAD_REQUEST, "invalid_batch");
    }
    let Ok(Batch { mut values }) = serde_json::from_slice(&bytes) else {
        return error(StatusCode::BAD_REQUEST, "invalid_batch");
    };
    if values.is_empty() || values.len() > MAX_VALUES {
        return error(StatusCode::BAD_REQUEST, "batch_size");
    }
    // Compact once so NULL slots never participate in checked arithmetic.
    let mut input: Vec<i64> = values.iter().flatten().copied().collect();
    let mut output = vec![0i64; input.len()];
    // SAFETY: the connection keeps the registry alive until join. All buffers
    // and the C string are borrowed only for this synchronous callback.
    let status = unsafe {
        invoke(
            std::ptr::with_exposed_provenance_mut(context),
            name.as_ptr(),
            input.as_mut_ptr(),
            output.as_mut_ptr(),
            input.len(),
        )
    };
    match status {
        0 => {
            for (slot, result) in values.iter_mut().flatten().zip(output) {
                *slot = result;
            }
            reply(StatusCode::OK, json!({"results":values}))
        }
        1 => error(StatusCode::NOT_FOUND, "unknown_service"),
        2 => error(StatusCode::UNPROCESSABLE_ENTITY, "bigint_overflow"),
        _ => error(StatusCode::INTERNAL_SERVER_ERROR, "execution_failed"),
    }
}

async fn listen(listener: TcpListener, token: [u8; 64], invoke: LoomInvoke, context: usize) {
    // One request at a time. Shutdown cancels the entire future, including
    // an idle socket, without waiting for the per-request deadline.
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let handler = service_fn(|req| async {
            Ok::<_, Infallible>(handle(req, &token, invoke, context).await)
        });
        let conn = http1::Builder::new()
            .keep_alive(false)
            .max_buf_size(8192)
            .serve_connection(TokioIo::new(stream), handler);
        let _ = timeout(Duration::from_secs(2), conn).await;
    }
}

fn start(
    port: u16,
    invoke: LoomInvoke,
    context: usize,
) -> Option<(Box<LoomHttp>, LoomHttpEndpoint)> {
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).ok()?;
    let token = *blake3::Hash::from_bytes(secret)
        .to_hex()
        .as_bytes()
        .first_chunk::<64>()?;
    let runtime = Builder::new_current_thread().enable_all().build().ok()?;
    let listener = runtime
        .block_on(TcpListener::bind((Ipv4Addr::LOCALHOST, port)))
        .ok()?;
    let port = listener.local_addr().ok()?.port();
    let (shutdown, stop) = oneshot::channel();
    let worker = thread::Builder::new()
        .name("loom-http".into())
        .spawn(move || {
            runtime.block_on(async {
                tokio::select! {
                    biased;
                    _ = stop => (),
                    _ = listen(listener, token, invoke, context) => (),
                }
            });
        })
        .ok()?;
    Some((
        Box::new(LoomHttp { shutdown, worker }),
        LoomHttpEndpoint { port, token },
    ))
}

/// Bind IPv4 loopback, returning an owned handle or NULL on failure.
///
/// # Safety
/// endpoint must be writable. The callback must be non-null, safe to call from a worker,
/// never unwind, and borrow its buffers only for the call. context must stay
/// live and synchronized until loom_http_stop returns.
#[no_mangle]
pub unsafe extern "C" fn loom_http_start(
    port: u16,
    invoke: LoomInvoke,
    context: *mut c_void,
    endpoint: *mut LoomHttpEndpoint,
) -> *mut LoomHttp {
    if endpoint.is_null() || context.is_null() {
        return std::ptr::null_mut();
    }
    let result = catch_unwind(|| start(port, invoke, context.expose_provenance()));
    if let Ok(Some((server, info))) = result {
        unsafe { endpoint.write(info) };
        Box::into_raw(server)
    } else {
        std::ptr::null_mut()
    }
}

/// Stop accepting requests and join the worker.
///
/// # Safety
/// server must be NULL or a live handle returned by loom_http_start. Call once
/// from the owning connection, never from the worker or while holding its lock.
#[no_mangle]
pub unsafe extern "C" fn loom_http_stop(server: *mut LoomHttp) {
    if !server.is_null() {
        let _ = catch_unwind(std::panic::AssertUnwindSafe(|| {
            let server = unsafe { Box::from_raw(server) };
            let _ = server.shutdown.send(());
            let _ = server.worker.join();
        }));
    }
}
