//! Separate loopback control plane. A bearer token controls one service namespace.
use super::{Error, Grant, Manifest, Registry, MAX_MANIFEST};
use constant_time_eq::constant_time_eq;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{
    body::{Bytes, Incoming},
    header::AUTHORIZATION,
    server::conn::http1,
    service::service_fn,
    Method, Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use std::{collections::BTreeMap, convert::Infallible, fs::File, path::Path, time::Duration};
use tokio::{net::TcpListener, time::timeout};

type Services = BTreeMap<String, Grant>;

pub(super) fn load(path: &Path, admin_port: u16) -> Result<Services, Error> {
    let file = File::open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err("make the grants file private (chmod 600)".into());
        }
    }
    let grants: Vec<Grant> =
        serde_json::from_reader(file).map_err(|_| "invalid registry grants")?;
    let mut services = Services::new();
    if grants.is_empty() {
        return Err("missing registry grants".into());
    }
    for grant in grants {
        if !grant.valid(admin_port)
            || services.values().any(|g| g.token == grant.token)
            || services.contains_key(&grant.service)
        {
            return Err("invalid or duplicate registry grant".into());
        }
        services.insert(grant.service.clone(), grant);
    }
    Ok(services)
}

async fn handle(
    request: Request<Incoming>,
    services: &Services,
    registry: &Registry,
) -> StatusCode {
    let mut headers = request.headers().get_all(AUTHORIZATION).iter();
    let Some(token) = headers
        .next()
        .and_then(|h| h.as_bytes().strip_prefix(b"Bearer "))
    else {
        return StatusCode::UNAUTHORIZED;
    };
    let Some(grant) = services
        .values()
        .find(|g| constant_time_eq(g.token.as_bytes(), token))
    else {
        return StatusCode::UNAUTHORIZED;
    };
    if headers.next().is_some() || request.uri().query().is_some() {
        return StatusCode::BAD_REQUEST;
    }
    match (request.method(), request.uri().path()) {
        (&Method::POST, "/operations") => {
            let Ok(body) = Limited::new(request.into_body(), MAX_MANIFEST)
                .collect()
                .await
            else {
                return StatusCode::PAYLOAD_TOO_LARGE;
            };
            let Ok(manifest) = Manifest::parse(&body.to_bytes()) else {
                return StatusCode::BAD_REQUEST;
            };
            match registry.register(grant, manifest) {
                Ok(()) => StatusCode::CREATED,
                Err("already_registered") => StatusCode::CONFLICT,
                Err("registry_full") => StatusCode::INSUFFICIENT_STORAGE,
                Err("api_unavailable") => StatusCode::SERVICE_UNAVAILABLE,
                Err(_) => StatusCode::FORBIDDEN,
            }
        }
        (&Method::DELETE, path)
            if path
                .strip_prefix("/operations/")
                .is_some_and(|name| registry.unregister(grant, name)) =>
        {
            StatusCode::NO_CONTENT
        }
        _ => StatusCode::NOT_FOUND,
    }
}

pub(super) async fn listen(
    listener: TcpListener,
    services: Services,
    registry: Registry,
) -> Result<(), Error> {
    // Serialize small admin requests independently of MCP and bound each connection.
    loop {
        let (stream, _) = listener.accept().await?;
        let handler = service_fn(|req| async {
            let mut response = Response::new(Empty::<Bytes>::new());
            *response.status_mut() = handle(req, &services, &registry).await;
            Ok::<_, Infallible>(response)
        });
        let conn = http1::Builder::new()
            .keep_alive(false)
            .max_buf_size(8192)
            .serve_connection(TokioIo::new(stream), handler);
        let _ = timeout(Duration::from_secs(2), conn).await;
    }
}
