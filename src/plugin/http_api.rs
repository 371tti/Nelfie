use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::sync::oneshot;

use wasmtime::AsContextMut;
use wasmtime::component::{
    Access as StoreAccess, Accessor, ComponentNamedList, FutureConsumer, FutureProducer,
    FutureReader, Lift, Linker, LinkerInstance, Lower, Resource, ResourceType, Source,
    StreamReader,
};
use wasmtime_wasi_http::p3::bindings::http::{client, types::*};
use wasmtime_wasi_http::{FieldMap, WasiHttp, WasiHttpCtx, WasiHttpCtxView, WasiHttpView};

use super::Access;
use super::execution::State;
use super::http_transport::{HttpTransport, TransferGate, destination};

type BodyResult = FutureReader<Result<(), ErrorCode>>;
type Trailers = FutureReader<Result<Option<Resource<Fields>>, ErrorCode>>;
type Bytes = StreamReader<u8>;

#[derive(Default)]
pub(super) struct HttpState {
    ctx: WasiHttpCtx,
    transport: HttpTransport,
    fields: BTreeMap<u32, Access>,
    requests: BTreeMap<u32, Access>,
    responses: BTreeMap<u32, Access>,
    transfers: BTreeMap<u32, Arc<TransferGate>>,
}

impl WasiHttpView for State {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.http.ctx,
            table: &mut self.table,
            hooks: &mut self.http.transport,
        }
    }
}

fn http_view(state: &mut State) -> WasiHttpCtxView<'_> {
    state.http()
}

pub(super) fn add_to_linker(linker: &mut Linker<State>) -> wasmtime::Result<()> {
    linker
        .instance("wasi:http/client@0.3.0")?
        .func_wrap_concurrent("send", |accessor, (request,): (Resource<Request>,)| {
            Box::pin(async move { send(accessor, request).await.map(|result| (result,)) })
        })?;

    let mut types = linker.instance("wasi:http/types@0.3.0")?;
    types.resource(
        "fields",
        ResourceType::host::<Fields>(),
        |mut store, rep| {
            store.data_mut().http.fields.remove(&rep);
            HostFields::drop(&mut store.data_mut().http(), Resource::new_own(rep))
        },
    )?;
    types.resource(
        "request-options",
        ResourceType::host::<RequestOptions>(),
        |mut store, rep| {
            HostRequestOptions::drop(&mut store.data_mut().http(), Resource::new_own(rep))
        },
    )?;
    types.resource(
        "request",
        ResourceType::host::<Request>(),
        |mut store, rep| {
            store.data_mut().http.requests.remove(&rep);
            WasiHttp::drop_request(store, Resource::new_own(rep))
        },
    )?;
    types.resource(
        "response",
        ResourceType::host::<Response>(),
        |mut store, rep| {
            store.data_mut().http.responses.remove(&rep);
            store.data_mut().http.transfers.remove(&rep);
            WasiHttp::drop_response(store, Resource::new_own(rep))
        },
    )?;

    macro_rules! bind {
        ($ty:literal, $operation:literal, $name:literal, $call:expr) => {
            scoped(
                &mut types,
                $name,
                concat!("core.wasi.http.types.", $ty, ".", $operation),
                $call,
            )?
        };
    }
    bind!(
        "fields",
        "constructor",
        "[constructor]fields",
        |state, ()| { HostFields::new(&mut state.http()) }
    );
    bind!(
        "fields",
        "from-list",
        "[static]fields.from-list",
        |state, (entries,): (Vec<(FieldName, FieldValue)>,)| {
            header(HostFields::from_list(&mut state.http(), entries))
        }
    );
    bind!("fields", "get", "[method]fields.get", |state,
                                                  (fields, name): (
        Resource<Fields>,
        FieldName
    )| {
        check(&state.http.fields, &fields)?;
        HostFields::get(&mut state.http(), fields, name)
    });
    bind!("fields", "has", "[method]fields.has", |state,
                                                  (fields, name): (
        Resource<Fields>,
        FieldName
    )| {
        check(&state.http.fields, &fields)?;
        HostFields::has(&mut state.http(), fields, name)
    });
    bind!("fields", "set", "[method]fields.set", |state,
                                                  (
        fields,
        name,
        values,
    ): (
        Resource<Fields>,
        FieldName,
        Vec<FieldValue>
    )| {
        check(&state.http.fields, &fields)?;
        header(HostFields::set(&mut state.http(), fields, name, values))
    });
    bind!("fields", "delete", "[method]fields.delete", |state,
                                                        (
        fields,
        name,
    ): (
        Resource<Fields>,
        FieldName
    )| {
        check(&state.http.fields, &fields)?;
        header(HostFields::delete(&mut state.http(), fields, name))
    });
    bind!(
        "fields",
        "get-and-delete",
        "[method]fields.get-and-delete",
        |state, (fields, name): (Resource<Fields>, FieldName)| {
            check(&state.http.fields, &fields)?;
            header(HostFields::get_and_delete(&mut state.http(), fields, name))
        }
    );
    bind!("fields", "append", "[method]fields.append", |state,
                                                        (
        fields,
        name,
        value,
    ): (
        Resource<Fields>,
        FieldName,
        FieldValue
    )| {
        check(&state.http.fields, &fields)?;
        header(HostFields::append(&mut state.http(), fields, name, value))
    });
    bind!(
        "fields",
        "copy-all",
        "[method]fields.copy-all",
        |state, (fields,): (Resource<Fields>,)| {
            check(&state.http.fields, &fields)?;
            HostFields::copy_all(&mut state.http(), fields)
        }
    );
    bind!("fields", "clone", "[method]fields.clone", |state,
                                                      (fields,): (
        Resource<Fields>,
    )| {
        let lease = check(&state.http.fields, &fields)?.cloned();
        let cloned = HostFields::clone(&mut state.http(), fields)?;
        copy_lease(&mut state.http.fields, &cloned, lease);
        Ok(cloned)
    });
    bind!(
        "request-options",
        "constructor",
        "[constructor]request-options",
        |state, ()| { HostRequestOptions::new(&mut state.http()) }
    );
    bind!(
        "request-options",
        "get-connect-timeout",
        "[method]request-options.get-connect-timeout",
        |state, (options,): (Resource<RequestOptions>,)| {
            HostRequestOptions::get_connect_timeout(&mut state.http(), options)
        }
    );
    bind!(
        "request-options",
        "set-connect-timeout",
        "[method]request-options.set-connect-timeout",
        |state, (options, value): (Resource<RequestOptions>, Option<u64>)| {
            option_result(HostRequestOptions::set_connect_timeout(
                &mut state.http(),
                options,
                value,
            ))
        }
    );
    bind!(
        "request-options",
        "get-first-byte-timeout",
        "[method]request-options.get-first-byte-timeout",
        |state, (options,): (Resource<RequestOptions>,)| {
            HostRequestOptions::get_first_byte_timeout(&mut state.http(), options)
        }
    );
    bind!(
        "request-options",
        "set-first-byte-timeout",
        "[method]request-options.set-first-byte-timeout",
        |state, (options, value): (Resource<RequestOptions>, Option<u64>)| {
            option_result(HostRequestOptions::set_first_byte_timeout(
                &mut state.http(),
                options,
                value,
            ))
        }
    );
    bind!(
        "request-options",
        "get-between-bytes-timeout",
        "[method]request-options.get-between-bytes-timeout",
        |state, (options,): (Resource<RequestOptions>,)| {
            HostRequestOptions::get_between_bytes_timeout(&mut state.http(), options)
        }
    );
    bind!(
        "request-options",
        "set-between-bytes-timeout",
        "[method]request-options.set-between-bytes-timeout",
        |state, (options, value): (Resource<RequestOptions>, Option<u64>)| {
            option_result(HostRequestOptions::set_between_bytes_timeout(
                &mut state.http(),
                options,
                value,
            ))
        }
    );
    bind!(
        "request-options",
        "clone",
        "[method]request-options.clone",
        |state, (options,): (Resource<RequestOptions>,)| {
            HostRequestOptions::clone(&mut state.http(), options)
        }
    );

    bind!(
        "request",
        "get-method",
        "[method]request.get-method",
        |state, (request,): (Resource<Request>,)| {
            check(&state.http.requests, &request)?;
            HostRequest::get_method(&mut state.http(), request)
        }
    );
    bind!(
        "request",
        "set-method",
        "[method]request.set-method",
        |state, (request, method): (Resource<Request>, Method)| {
            check(&state.http.requests, &request)?;
            HostRequest::set_method(&mut state.http(), request, method)
        }
    );
    bind!(
        "request",
        "get-path-with-query",
        "[method]request.get-path-with-query",
        |state, (request,): (Resource<Request>,)| {
            check(&state.http.requests, &request)?;
            HostRequest::get_path_with_query(&mut state.http(), request)
        }
    );
    bind!(
        "request",
        "set-path-with-query",
        "[method]request.set-path-with-query",
        |state, (request, path): (Resource<Request>, Option<String>)| {
            check(&state.http.requests, &request)?;
            HostRequest::set_path_with_query(&mut state.http(), request, path)
        }
    );
    bind!(
        "request",
        "get-scheme",
        "[method]request.get-scheme",
        |state, (request,): (Resource<Request>,)| {
            check(&state.http.requests, &request)?;
            HostRequest::get_scheme(&mut state.http(), request)
        }
    );
    bind!(
        "request",
        "set-scheme",
        "[method]request.set-scheme",
        |state, (request, scheme): (Resource<Request>, Option<Scheme>)| {
            check(&state.http.requests, &request)?;
            HostRequest::set_scheme(&mut state.http(), request, scheme)
        }
    );
    bind!(
        "request",
        "get-authority",
        "[method]request.get-authority",
        |state, (request,): (Resource<Request>,)| {
            check(&state.http.requests, &request)?;
            HostRequest::get_authority(&mut state.http(), request)
        }
    );
    bind!(
        "request",
        "set-authority",
        "[method]request.set-authority",
        |state, (request, authority): (Resource<Request>, Option<String>)| {
            check(&state.http.requests, &request)?;
            HostRequest::set_authority(&mut state.http(), request, authority)
        }
    );
    bind!(
        "request",
        "get-options",
        "[method]request.get-options",
        |state, (request,): (Resource<Request>,)| {
            check(&state.http.requests, &request)?;
            HostRequest::get_options(&mut state.http(), request)
        }
    );
    bind!(
        "request",
        "get-headers",
        "[method]request.get-headers",
        |state, (request,): (Resource<Request>,)| {
            let lease = check(&state.http.requests, &request)?.cloned();
            let fields = HostRequest::get_headers(&mut state.http(), request)?;
            copy_lease(&mut state.http.fields, &fields, lease);
            Ok(fields)
        }
    );
    bind!(
        "response",
        "get-status-code",
        "[method]response.get-status-code",
        |state, (response,): (Resource<Response>,)| {
            check(&state.http.responses, &response)?;
            HostResponse::get_status_code(&mut state.http(), response)
        }
    );
    bind!(
        "response",
        "set-status-code",
        "[method]response.set-status-code",
        |state, (response, status): (Resource<Response>, u16)| {
            check(&state.http.responses, &response)?;
            HostResponse::set_status_code(&mut state.http(), response, status)
        }
    );
    bind!(
        "response",
        "get-headers",
        "[method]response.get-headers",
        |state, (response,): (Resource<Response>,)| {
            let lease = check(&state.http.responses, &response)?.cloned();
            let fields = HostResponse::get_headers(&mut state.http(), response)?;
            copy_lease(&mut state.http.fields, &fields, lease);
            Ok(fields)
        }
    );

    types.func_wrap(
        "[static]request.new",
        |mut store,
         (headers, contents, trailers, options): (
            Resource<Fields>,
            Option<Bytes>,
            Trailers,
            Option<Resource<RequestOptions>>,
        )| {
            let state = store.data_mut();
            let _lease = state.wasi_access("core.wasi.http.types.request.new")?;
            let lease = check(&state.http.fields, &headers)?.cloned();
            state.http.fields.remove(&headers.rep());
            let pair = <WasiHttp as HostRequestWithStore<State>>::new(
                StoreAccess::<State, WasiHttp>::new(store.as_context_mut(), http_view),
                headers,
                contents,
                trailers,
                options,
            )?;
            copy_lease(&mut store.data_mut().http.requests, &pair.0, lease);
            Ok((pair,))
        },
    )?;
    types.func_wrap(
        "[static]response.new",
        |mut store, (headers, contents, trailers): (Resource<Fields>, Option<Bytes>, Trailers)| {
            let state = store.data_mut();
            let _lease = state.wasi_access("core.wasi.http.types.response.new")?;
            let lease = check(&state.http.fields, &headers)?.cloned();
            state.http.fields.remove(&headers.rep());
            let pair = <WasiHttp as HostResponseWithStore<State>>::new(
                StoreAccess::<State, WasiHttp>::new(store.as_context_mut(), http_view),
                headers,
                contents,
                trailers,
            )?;
            copy_lease(&mut store.data_mut().http.responses, &pair.0, lease);
            Ok((pair,))
        },
    )?;
    types.func_wrap(
        "[static]request.consume-body",
        |mut store, (request, result): (Resource<Request>, BodyResult)| {
            let state = store.data_mut();
            let mut lease = state.wasi_access("core.wasi.http.types.request.consume-body")?;
            append_resource_lease(&mut lease, check(&state.http.requests, &request)?)?;
            state.http.requests.remove(&request.rep());
            let (body, trailers) = <WasiHttp as HostRequestWithStore<State>>::consume_body(
                StoreAccess::<State, WasiHttp>::new(store.as_context_mut(), http_view),
                request,
                result,
            )?;
            let trailers = relay_trailers(&mut store, trailers, lease)?;
            Ok(((body, trailers),))
        },
    )?;
    types.func_wrap(
        "[static]response.consume-body",
        |mut store, (response, result): (Resource<Response>, BodyResult)| {
            let state = store.data_mut();
            let mut lease = state.wasi_access("core.wasi.http.types.response.consume-body")?;
            append_resource_lease(&mut lease, check(&state.http.responses, &response)?)?;
            state.http.responses.remove(&response.rep());
            if let Some(transfer) = state.http.transfers.remove(&response.rep()) {
                transfer.consume(lease.clone());
            }
            let (body, trailers) = <WasiHttp as HostResponseWithStore<State>>::consume_body(
                StoreAccess::<State, WasiHttp>::new(store.as_context_mut(), http_view),
                response,
                result,
            )?;
            let trailers = relay_trailers(&mut store, trailers, lease)?;
            Ok(((body, trailers),))
        },
    )?;
    Ok(())
}

fn scoped<P, R>(
    types: &mut LinkerInstance<State>,
    name: &str,
    scope: &'static str,
    call: impl Fn(&mut State, P) -> wasmtime::Result<R> + Send + Sync + 'static,
) -> wasmtime::Result<()>
where
    P: ComponentNamedList + Lift + 'static,
    R: Lower + 'static,
{
    types.func_wrap(name, move |mut store, params| {
        let state = store.data_mut();
        let _lease = state.wasi_access(scope)?;
        call(state, params).map(|value| (value,))
    })
}

fn header<T>(
    result: Result<T, wasmtime_wasi::TrappableError<HeaderError>>,
) -> wasmtime::Result<Result<T, HeaderError>> {
    result.map(Ok).or_else(|error| error.downcast().map(Err))
}

fn option_result<T>(
    result: Result<T, wasmtime_wasi::TrappableError<RequestOptionsError>>,
) -> wasmtime::Result<Result<T, RequestOptionsError>> {
    result.map(Ok).or_else(|error| error.downcast().map(Err))
}

fn check<'a, T: 'static>(
    leases: &'a BTreeMap<u32, Access>,
    resource: &Resource<T>,
) -> wasmtime::Result<Option<&'a Access>> {
    let lease = leases.get(&resource.rep());
    wasmtime::ensure!(
        lease.is_none_or(Access::is_live),
        "HTTP resource permission expired"
    );
    Ok(lease)
}

fn copy_lease<T: 'static>(
    leases: &mut BTreeMap<u32, Access>,
    resource: &Resource<T>,
    lease: Option<Access>,
) {
    if let Some(lease) = lease {
        leases.insert(resource.rep(), lease);
    }
}

trait DropHttp {
    fn drop_request(
        store: wasmtime::StoreContextMut<'_, State>,
        resource: Resource<Request>,
    ) -> wasmtime::Result<()>;
    fn drop_response(
        store: wasmtime::StoreContextMut<'_, State>,
        resource: Resource<Response>,
    ) -> wasmtime::Result<()>;
}

impl DropHttp for WasiHttp {
    fn drop_request(
        store: wasmtime::StoreContextMut<'_, State>,
        resource: Resource<Request>,
    ) -> wasmtime::Result<()> {
        <Self as HostRequestWithStore<State>>::drop(
            StoreAccess::<State, WasiHttp>::new(store, http_view),
            resource,
        )
    }

    fn drop_response(
        store: wasmtime::StoreContextMut<'_, State>,
        resource: Resource<Response>,
    ) -> wasmtime::Result<()> {
        <Self as HostResponseWithStore<State>>::drop(
            StoreAccess::<State, WasiHttp>::new(store, http_view),
            resource,
        )
    }
}

async fn send(
    accessor: &Accessor<State>,
    request: Resource<Request>,
) -> wasmtime::Result<Result<Resource<Response>, ErrorCode>> {
    let policy = accessor.with(|mut access| {
        let state = access.data_mut();
        let data = state
            .table
            .get(&request)
            .map_err(|_| ErrorCode::HttpRequestUriInvalid)?;
        let scheme = data.scheme.as_ref().unwrap_or(&http::uri::Scheme::HTTPS);
        let authority = data
            .authority
            .as_ref()
            .ok_or(ErrorCode::HttpRequestUriInvalid)?;
        let url = destination(scheme, authority).ok_or(ErrorCode::HttpRequestUriInvalid)?;
        let mut lease = state
            .http_access(&url)
            .ok_or(ErrorCode::HttpRequestDenied)?;
        if let Some(derived) = state.http.requests.get(&request.rep()) {
            if !lease.extend(derived) || !lease.is_live() {
                return Err(ErrorCode::HttpRequestDenied);
            }
        }
        state.http.requests.remove(&request.rep());
        let transfer = Arc::new(TransferGate::new(lease.clone()));
        state
            .http
            .transport
            .prepare(url.origin(), Arc::clone(&transfer));
        Ok((lease, transfer))
    });
    let (lease, transfer) = match policy {
        Ok(lease) => lease,
        Err(error) => {
            accessor.with(|mut access| {
                access.data_mut().http.requests.remove(&request.rep());
                WasiHttp::drop_request(access.as_context_mut(), request)
            })?;
            return Ok(Err(error));
        }
    };
    let host = accessor.with_getter::<WasiHttp>(http_view);
    let response = <WasiHttp as client::HostWithStore<State>>::send(&host, request).await;
    accessor.with(|mut access| {
        let state = access.data_mut();
        state.http.transport.clear();
        match response {
            Ok(response) if lease.is_live() => {
                state.http.responses.insert(response.rep(), lease);
                state.http.transfers.insert(response.rep(), transfer);
                Ok(Ok(response))
            }
            Ok(response) => {
                WasiHttp::drop_response(access.as_context_mut(), response)?;
                Ok(Err(ErrorCode::HttpRequestDenied))
            }
            Err(error) => {
                let error = Host::convert_error_code(&mut state.http(), error)?;
                Ok(Err(error))
            }
        }
    })
}

fn append_resource_lease(lease: &mut Access, source: Option<&Access>) -> wasmtime::Result<()> {
    wasmtime::ensure!(
        source.is_none_or(|source| lease.extend(source)),
        "HTTP resource chain exceeds the limit"
    );
    Ok(())
}

type UnboundTrailers = Result<Option<FieldMap>, ErrorCode>;

fn relay_trailers(
    store: &mut wasmtime::StoreContextMut<'_, State>,
    trailers: Trailers,
    lease: Access,
) -> wasmtime::Result<Trailers> {
    let (sender, receiver) = oneshot::channel();
    trailers.pipe(store.as_context_mut(), TakeTrailers(Some(sender)))?;
    let watch = lease.clone();
    FutureReader::new(
        store,
        ProduceTrailers {
            receiver,
            cancelled: Box::pin(async move { watch.cancelled().await }),
            lease,
        },
    )
}

struct TakeTrailers(Option<oneshot::Sender<UnboundTrailers>>);

impl FutureConsumer<State> for TakeTrailers {
    type Item = Result<Option<Resource<Fields>>, ErrorCode>;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        mut store: wasmtime::StoreContextMut<'_, State>,
        mut source: Source<'_, Self::Item>,
        _: bool,
    ) -> Poll<wasmtime::Result<()>> {
        let mut buffer = None;
        source.read(store.as_context_mut(), &mut buffer)?;
        if let Some(value) = buffer {
            let result = match value {
                Ok(Some(fields)) => {
                    let state = store.data_mut();
                    state.http.fields.remove(&fields.rep());
                    Ok(Some(state.table.delete(fields)?))
                }
                Ok(None) => Ok(None),
                Err(error) => Err(error),
            };
            if let Some(sender) = self.0.take() {
                let _ = sender.send(result);
            }
        }
        Poll::Ready(Ok(()))
    }
}

struct ProduceTrailers {
    receiver: oneshot::Receiver<UnboundTrailers>,
    cancelled: Pin<Box<dyn Future<Output = ()> + Send>>,
    lease: Access,
}

impl FutureProducer<State> for ProduceTrailers {
    type Item = Result<Option<Resource<Fields>>, ErrorCode>;

    fn poll_produce(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: wasmtime::StoreContextMut<'_, State>,
        finish: bool,
    ) -> Poll<wasmtime::Result<Option<Self::Item>>> {
        if !self.lease.is_live() || self.cancelled.as_mut().poll(cx).is_ready() {
            self.receiver.close();
            return Poll::Ready(Ok(Some(Err(ErrorCode::HttpRequestDenied))));
        }
        let value = match Pin::new(&mut self.receiver).poll(cx) {
            Poll::Ready(Ok(value)) => value,
            Poll::Ready(Err(_)) => Err(ErrorCode::HttpProtocolError),
            Poll::Pending if finish => return Poll::Ready(Ok(None)),
            Poll::Pending => return Poll::Pending,
        };
        let result = match value {
            Ok(Some(fields)) => {
                let state = store.data_mut();
                let resource = state.table.push(fields)?;
                state.http.fields.insert(resource.rep(), self.lease.clone());
                Ok(Some(resource))
            }
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        };
        Poll::Ready(Ok(Some(result)))
    }
}
