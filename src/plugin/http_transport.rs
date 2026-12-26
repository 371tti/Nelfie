use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use http::header::{CONTENT_LENGTH, HOST};
use http::uri::{Authority, Scheme};
use http::{Request, Response, Uri};
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::{Instant, Sleep};
use tokio_util::bytes::Bytes;
use url::{Origin, Url};
use wasmtime_wasi_http::{Error, RequestOptions, WasiBody, WasiHttpHooks, default_send_request};

use super::Access;

const MAX_TRANSFERS: usize = 4;
const MAX_HEADERS: usize = 64 * 1024;
const MAX_BODY: u64 = 16 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(10);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30);

type Io = Box<dyn Future<Output = Result<(), Error>> + Send>;
type Outgoing = Box<dyn Future<Output = Result<(Response<WasiBody>, Io), Error>> + Send>;

pub(super) struct HttpTransport {
    next: Option<(Origin, Arc<TransferGate>)>,
    connections: Arc<Semaphore>,
}

impl Default for HttpTransport {
    fn default() -> Self {
        Self {
            next: None,
            connections: Arc::new(Semaphore::new(MAX_TRANSFERS)),
        }
    }
}

impl HttpTransport {
    pub(super) fn prepare(&mut self, origin: Origin, access: Arc<TransferGate>) {
        self.next = Some((origin, access));
    }

    pub(super) fn clear(&mut self) {
        self.next = None;
    }
}

impl WasiHttpHooks for HttpTransport {
    fn send_request(
        &mut self,
        request: Request<WasiBody>,
        options: Option<RequestOptions>,
        _: Io,
    ) -> Outgoing {
        let policy = self.next.take();
        let connections = Arc::clone(&self.connections);
        Box::new(async move {
            let (origin, access) = policy.ok_or(Error::HttpRequestDenied)?;
            if !access.is_live() {
                return Err(Error::HttpRequestDenied);
            }
            let uri = request.uri();
            let url = destination(
                uri.scheme().ok_or(Error::HttpRequestUriInvalid)?,
                uri.authority().ok_or(Error::HttpRequestUriInvalid)?,
            )
            .ok_or(Error::HttpRequestUriInvalid)?;
            if url.origin() != origin {
                return Err(Error::HttpRequestDenied);
            }
            let origin_label = url.origin().ascii_serialization();

            let permit = connections
                .try_acquire_owned()
                .map_err(|_| Error::ConnectionLimitReached)?;
            let transfer = Arc::new(Transfer {
                gate: access,
                expires: Instant::now() + TRANSFER_TIMEOUT,
                _permit: permit,
            });
            let (mut parts, body) = request.into_parts();
            let method = parts.method.clone();
            let log_path = parts.uri.path().to_owned();
            let canonical = origin_label.clone();
            let authority = canonical
                .split_once("://")
                .ok_or(Error::HttpRequestUriInvalid)?
                .1;
            let path_and_query = parts
                .uri
                .path_and_query()
                .map_or("/", |value| value.as_str())
                .to_owned();
            parts.uri = Uri::builder()
                .scheme(url.scheme())
                .authority(authority)
                .path_and_query(path_and_query.as_str())
                .build()
                .map_err(|_| Error::HttpRequestUriInvalid)?;
            parts.headers.insert(
                HOST,
                authority
                    .parse()
                    .map_err(|_| Error::HttpRequestUriInvalid)?,
            );
            limit_content_length(&parts.headers, Direction::Upload)?;
            let request =
                Request::from_parts(parts, GuardBody::new(body, &transfer, Direction::Upload));
            let options = options.unwrap_or_default();
            let options = RequestOptions {
                connect_timeout: Some(
                    options
                        .connect_timeout
                        .unwrap_or(CONNECT_TIMEOUT)
                        .min(CONNECT_TIMEOUT),
                ),
                first_byte_timeout: Some(
                    options
                        .first_byte_timeout
                        .unwrap_or(IDLE_TIMEOUT)
                        .min(IDLE_TIMEOUT),
                ),
                between_bytes_timeout: Some(
                    options
                        .between_bytes_timeout
                        .unwrap_or(IDLE_TIMEOUT)
                        .min(IDLE_TIMEOUT),
                ),
            };
            let (response, io) = match transfer
                .until(default_send_request(request, Some(options)))
                .await
            {
                Ok(result) => result,
                Err(error) => {
                    tracing::warn!(
                        origin = %origin_label,
                        %method,
                        path = %log_path,
                        "Plugin HTTP request failed before receiving a response"
                    );
                    return Err(error);
                }
            };
            if !response.status().is_success() {
                tracing::warn!(
                    origin = %origin_label,
                    %method,
                    path = %log_path,
                    status = response.status().as_u16(),
                    "Plugin HTTP endpoint returned a non-success status"
                );
            }
            limit_content_length(response.headers(), Direction::Download)?;
            if !headers_fit(response.headers()) {
                return Err(Error::HttpResponseHeaderSectionSize(Some(
                    MAX_HEADERS as u32,
                )));
            }
            let response = response
                .map(|body| GuardBody::new(body, &transfer, Direction::Download).boxed_unsync());
            let io: Io = Box::new(async move { transfer.until(io).await });
            Ok((response, io))
        })
    }
}

pub(super) fn destination(scheme: &Scheme, authority: &Authority) -> Option<Url> {
    if (*scheme != Scheme::HTTP && *scheme != Scheme::HTTPS) || authority.as_str().contains('@') {
        return None;
    }
    let url = Url::parse(&format!("{scheme}://{authority}/")).ok()?;
    (url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

struct Transfer {
    gate: Arc<TransferGate>,
    expires: Instant,
    _permit: OwnedSemaphorePermit,
}

impl Transfer {
    async fn until<T>(&self, future: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
        tokio::select! {
            biased;
            _ = self.gate.cancelled() => Err(Error::HttpRequestDenied),
            _ = tokio::time::sleep_until(self.expires) => Err(Error::ConnectionTimeout),
            result = future => result,
        }
    }
}

pub(super) struct TransferGate {
    send: Access,
    consumer: watch::Sender<Option<Access>>,
}

impl TransferGate {
    pub(super) fn new(send: Access) -> Self {
        Self {
            send,
            consumer: watch::channel(None).0,
        }
    }

    pub(super) fn consume(&self, consumer: Access) {
        self.consumer.send_replace(Some(consumer));
    }

    fn is_live(&self) -> bool {
        self.send.is_live() && self.consumer.borrow().as_ref().is_none_or(Access::is_live)
    }

    async fn cancelled(&self) {
        let mut changes = self.consumer.subscribe();
        let consumer = async {
            let current = changes.borrow_and_update().clone();
            if let Some(current) = current {
                current.cancelled().await;
                return;
            }
            if changes.changed().await.is_ok() {
                let current = changes.borrow_and_update().clone();
                if let Some(current) = current {
                    current.cancelled().await;
                }
            }
        };
        tokio::select! {
            _ = self.send.cancelled() => {}
            _ = consumer => {}
        }
    }
}

#[derive(Clone, Copy)]
enum Direction {
    Upload,
    Download,
}

impl Direction {
    fn size_error(self) -> Error {
        match self {
            Self::Upload => Error::HttpRequestBodySize(Some(MAX_BODY)),
            Self::Download => Error::HttpResponseBodySize(Some(MAX_BODY)),
        }
    }
}

struct GuardBody<B> {
    body: Option<Pin<Box<B>>>,
    transfer: Arc<Transfer>,
    cancelled: Pin<Box<dyn Future<Output = ()> + Send>>,
    deadline: Pin<Box<Sleep>>,
    bytes_left: u64,
    direction: Direction,
}

impl<B> GuardBody<B> {
    fn new(body: B, transfer: &Arc<Transfer>, direction: Direction) -> Self {
        let gate = Arc::clone(&transfer.gate);
        Self {
            body: Some(Box::pin(body)),
            transfer: Arc::clone(transfer),
            cancelled: Box::pin(async move { gate.cancelled().await }),
            deadline: Box::pin(tokio::time::sleep_until(transfer.expires)),
            bytes_left: MAX_BODY,
            direction,
        }
    }
}

impl<B: Body<Data = Bytes, Error = Error>> Body for GuardBody<B> {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Error>>> {
        if self.body.is_none() {
            return Poll::Ready(None);
        }
        let failure =
            if !self.transfer.gate.is_live() || self.cancelled.as_mut().poll(cx).is_ready() {
                Some(Error::HttpRequestDenied)
            } else if self.deadline.as_mut().poll(cx).is_ready() {
                Some(Error::ConnectionTimeout)
            } else {
                None
            };
        if let Some(error) = failure {
            self.body.take();
            return Poll::Ready(Some(Err(error)));
        }
        match self.body.as_mut().unwrap().as_mut().poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                let len = frame.data_ref().map_or(0, |bytes| bytes.len() as u64);
                let oversized = frame
                    .trailers_ref()
                    .is_some_and(|trailers| !headers_fit(trailers));
                if len > self.bytes_left || oversized {
                    self.body.take();
                    return Poll::Ready(Some(Err(self.direction.size_error())));
                }
                self.bytes_left -= len;
                Poll::Ready(Some(Ok(frame)))
            }
            poll @ (Poll::Ready(None) | Poll::Ready(Some(Err(_)))) => {
                self.body.take();
                poll
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.body.as_ref().is_none_or(|body| body.is_end_stream())
    }

    fn size_hint(&self) -> SizeHint {
        self.body
            .as_ref()
            .map(|body| body.size_hint())
            .unwrap_or_else(|| SizeHint::with_exact(0))
    }
}

fn limit_content_length(headers: &http::HeaderMap, direction: Direction) -> Result<(), Error> {
    if headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|len| len.parse::<u64>().ok())
        .is_some_and(|len| len > MAX_BODY)
    {
        return Err(direction.size_error());
    }
    Ok(())
}

fn headers_fit(headers: &http::HeaderMap) -> bool {
    headers
        .iter()
        .map(|(name, value)| name.as_str().len() + value.as_bytes().len())
        .sum::<usize>()
        <= MAX_HEADERS
}

#[cfg(test)]
mod tests {
    use super::{HttpTransport, MAX_TRANSFERS};

    #[test]
    fn transfer_slots_are_bounded_and_reclaimed_per_instance() {
        let first = HttpTransport::default();
        let held = (0..MAX_TRANSFERS)
            .map(|_| first.connections.clone().try_acquire_owned().unwrap())
            .collect::<Vec<_>>();
        assert!(first.connections.clone().try_acquire_owned().is_err());

        let second = HttpTransport::default();
        let other_instance_slot = second.connections.clone().try_acquire_owned();
        assert!(other_instance_slot.is_ok());

        drop(held);
        assert!(first.connections.clone().try_acquire_owned().is_ok());
    }
}
