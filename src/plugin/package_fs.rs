use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::sync::oneshot;
use wasmtime::StoreContextMut;
use wasmtime::component::{
    ComponentNamedList, Destination, FutureReader, Lift, Linker, LinkerInstance, Lower, Resource,
    ResourceType, StreamProducer, StreamReader, StreamResult, VecBuffer,
};
use wasmtime_wasi::p3::bindings::filesystem::types::{
    DescriptorFlags, DescriptorStat, DescriptorType, DirectoryEntry, ErrorCode, OpenFlags,
    PathFlags,
};

use super::Access;
use super::execution::State;

type FsResult<T> = Result<T, ErrorCode>;

const PREOPENS: &str = "core.wasi.filesystem.preopens.get-directories";

pub(super) fn add_to_linker(linker: &mut Linker<State>) -> wasmtime::Result<()> {
    linker
        .instance("wasi:filesystem/preopens@0.3.0")?
        .func_wrap("get-directories", |mut store, (): ()| {
            let state = store.data_mut();
            let lease = state.wasi_access(PREOPENS)?;
            let root = state.table.push(Descriptor {
                path: String::new(),
                kind: DescriptorType::Directory,
                flags: DescriptorFlags::READ,
                lease,
            })?;
            Ok((vec![(root, "/package".to_owned())],))
        })?;

    let mut types = linker.instance("wasi:filesystem/types@0.3.0")?;
    types.resource(
        "descriptor",
        ResourceType::host::<Descriptor>(),
        |mut store, rep| {
            store
                .data_mut()
                .table
                .delete(Resource::<Descriptor>::new_own(rep))?;
            Ok(())
        },
    )?;

    method(
        &mut types,
        "get-flags",
        "core.wasi.filesystem.types.descriptor.get-flags",
        |state, lease, (fd,): (Resource<Descriptor>,)| Ok(descriptor(state, &fd, &lease)?.flags),
    )?;
    method(
        &mut types,
        "get-type",
        "core.wasi.filesystem.types.descriptor.get-type",
        |state, lease, (fd,): (Resource<Descriptor>,)| {
            Ok(descriptor(state, &fd, &lease)?.kind.clone())
        },
    )?;
    method(
        &mut types,
        "stat",
        "core.wasi.filesystem.types.descriptor.stat",
        |state, lease, (fd,): (Resource<Descriptor>,)| {
            let descriptor = descriptor(state, &fd, &lease)?;
            stat(state, &descriptor.path)
        },
    )?;
    method(
        &mut types,
        "stat-at",
        "core.wasi.filesystem.types.descriptor.stat-at",
        |state, lease, (fd, _, path): (Resource<Descriptor>, PathFlags, String)| {
            let parent = descriptor(state, &fd, &lease)?;
            stat(state, &relative(parent, &path)?)
        },
    )?;
    method(
        &mut types,
        "open-at",
        "core.wasi.filesystem.types.descriptor.open-at",
        |state,
         mut lease,
         (fd, _, path, options, flags): (
            Resource<Descriptor>,
            PathFlags,
            String,
            OpenFlags,
            DescriptorFlags,
        )| {
            if !OpenFlags::DIRECTORY.contains(options) || !DescriptorFlags::READ.contains(flags) {
                return Err(ErrorCode::ReadOnly);
            }
            let parent = descriptor(state, &fd, &lease)?;
            let path = relative(parent, &path)?;
            let kind = stat(state, &path)?.type_;
            if options.contains(OpenFlags::DIRECTORY) && !matches!(kind, DescriptorType::Directory)
            {
                return Err(ErrorCode::NotDirectory);
            }
            if !lease.extend(&parent.lease) {
                return Err(ErrorCode::Overflow);
            }
            state
                .table
                .push(Descriptor {
                    path,
                    kind,
                    flags,
                    lease,
                })
                .map_err(|_| ErrorCode::InsufficientMemory)
        },
    )?;

    types.func_wrap(
        "[method]descriptor.read-via-stream",
        |mut store, (fd, offset): (Resource<Descriptor>, u64)| {
            let source = (|| {
                let state = store.data_mut();
                let mut lease = lease(
                    state,
                    "core.wasi.filesystem.types.descriptor.read-via-stream",
                )?;
                let desc = descriptor(state, &fd, &lease)?;
                if !desc.flags.contains(DescriptorFlags::READ) {
                    return Err(ErrorCode::Access);
                }
                if matches!(desc.kind, DescriptorType::Directory) {
                    return Err(ErrorCode::IsDirectory);
                }
                if !lease.extend(&desc.lease) {
                    return Err(ErrorCode::Overflow);
                }
                let bytes = state.package.file(&desc.path).ok_or(ErrorCode::NoEntry)?;
                let offset = usize::try_from(offset)
                    .unwrap_or(usize::MAX)
                    .min(bytes.len());
                Ok((FileBytes { bytes, offset }, lease))
            })();
            stream(&mut store, source).map(|value| (value,))
        },
    )?;
    types.func_wrap(
        "[method]descriptor.read-directory",
        |mut store, (fd,): (Resource<Descriptor>,)| {
            let source = (|| {
                let state = store.data_mut();
                let mut lease = lease(
                    state,
                    "core.wasi.filesystem.types.descriptor.read-directory",
                )?;
                let desc = descriptor(state, &fd, &lease)?;
                if !desc.flags.contains(DescriptorFlags::READ) {
                    return Err(ErrorCode::Access);
                }
                if !lease.extend(&desc.lease) {
                    return Err(ErrorCode::Overflow);
                }
                let prefix = relative(desc, ".")?;
                let prefix = if prefix.is_empty() {
                    prefix
                } else {
                    format!("{prefix}/")
                };
                let mut entries = BTreeMap::new();
                for (path, _) in state.package.files() {
                    if let Some(path) = path.strip_prefix(&prefix) {
                        let (name, kind) = path
                            .split_once('/')
                            .map_or((path, DescriptorType::RegularFile), |(name, _)| {
                                (name, DescriptorType::Directory)
                            });
                        entries.insert(name, kind);
                    }
                }
                let items = entries
                    .into_iter()
                    .map(|(name, type_)| DirectoryEntry {
                        type_,
                        name: name.to_owned(),
                    })
                    .collect::<Vec<_>>();
                Ok((items.into_iter(), lease))
            })();
            stream(&mut store, source).map(|value| (value,))
        },
    )?;
    Ok(())
}

struct Descriptor {
    path: String,
    kind: DescriptorType,
    flags: DescriptorFlags,
    lease: Access,
}

fn lease(state: &State, scope: &str) -> FsResult<Access> {
    state.wasi_access(scope).map_err(|_| ErrorCode::Access)
}

fn descriptor<'a>(
    state: &'a State,
    fd: &Resource<Descriptor>,
    lease: &Access,
) -> FsResult<&'a Descriptor> {
    let desc = state.table.get(fd).map_err(|_| ErrorCode::BadDescriptor)?;
    if !lease.is_live() || !desc.lease.is_live() {
        return Err(ErrorCode::Access);
    }
    Ok(desc)
}

fn relative(parent: &Descriptor, path: &str) -> FsResult<String> {
    if !matches!(parent.kind, DescriptorType::Directory) {
        return Err(ErrorCode::NotDirectory);
    }
    if path.is_empty() || path.starts_with('/') || path.contains(['\\', ':', '\0']) {
        return Err(ErrorCode::Invalid);
    }
    let mut result = parent.path.clone();
    for name in path.split('/') {
        if name == ".." {
            return Err(ErrorCode::Access);
        }
        if name.is_empty() || name == "." {
            continue;
        }
        if !result.is_empty() {
            result.push('/');
        }
        result.push_str(name);
        if result.len() > 512 {
            return Err(ErrorCode::NameTooLong);
        }
    }
    Ok(result)
}

fn stat(state: &State, path: &str) -> FsResult<DescriptorStat> {
    let (type_, size) = if let Some(bytes) = state.package.file(path) {
        (DescriptorType::RegularFile, bytes.len() as u64)
    } else if path.is_empty() || state.package.contains_directory(path) {
        (DescriptorType::Directory, 0)
    } else {
        return Err(ErrorCode::NoEntry);
    };
    Ok(DescriptorStat {
        type_,
        size,
        link_count: 1,
        data_access_timestamp: None,
        data_modification_timestamp: None,
        status_change_timestamp: None,
    })
}

fn method<Params, Return>(
    instance: &mut LinkerInstance<State>,
    name: &str,
    scope: &'static str,
    operation: impl Fn(&mut State, Access, Params) -> FsResult<Return> + Copy + Send + Sync + 'static,
) -> wasmtime::Result<()>
where
    Params: ComponentNamedList + Lift + Send + 'static,
    Return: Lower + Send + 'static,
{
    let name = format!("[method]descriptor.{name}");
    instance.func_wrap_concurrent(&name, move |accessor, params| {
        Box::pin(async move {
            let result = accessor.with(|mut access| {
                let state = access.data_mut();
                let lease = lease(state, scope)?;
                operation(state, lease, params)
            });
            Ok((result,))
        })
    })
}

struct FileBytes {
    bytes: Arc<Vec<u8>>,
    offset: usize,
}

impl Iterator for FileBytes {
    type Item = u8;

    fn next(&mut self) -> Option<u8> {
        let byte = *self.bytes.get(self.offset)?;
        self.offset += 1;
        Some(byte)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let size = self.bytes.len() - self.offset;
        (size, Some(size))
    }
}

struct Producer<I> {
    source: Option<(I, Access)>,
    done: Option<oneshot::Sender<FsResult<()>>>,
}

impl<I> StreamProducer<State> for Producer<I>
where
    I: Iterator + Send + Unpin + 'static,
    I::Item: Lift + Lower + Send + Sync + 'static,
{
    type Item = I::Item;
    type Buffer = VecBuffer<I::Item>;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        mut store: StoreContextMut<'a, State>,
        mut destination: Destination<'a, Self::Item, Self::Buffer>,
        _: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let Some((items, lease)) = &mut self.source else {
            return Poll::Ready(Ok(StreamResult::Dropped));
        };
        if !lease.is_live() {
            if let Some(done) = self.done.take() {
                let _ = done.send(Err(ErrorCode::Access));
            }
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        let capacity = destination.remaining(&mut store).unwrap_or(8192).min(8192);
        let batch: Vec<_> = items.take(capacity).collect();
        let done = capacity != 0 && batch.is_empty();
        destination.set_buffer(VecBuffer::from(batch));
        Poll::Ready(Ok(if done {
            StreamResult::Dropped
        } else {
            StreamResult::Completed
        }))
    }
}

impl<I> Drop for Producer<I> {
    fn drop(&mut self) {
        if let Some(done) = self.done.take() {
            let _ = done.send(Ok(()));
        }
    }
}

type Read<T> = (StreamReader<T>, FutureReader<FsResult<()>>);

fn stream<I>(
    store: &mut StoreContextMut<'_, State>,
    source: FsResult<(I, Access)>,
) -> wasmtime::Result<Read<I::Item>>
where
    I: Iterator + Send + Unpin + 'static,
    I::Item: Lift + Lower + Send + Sync + 'static,
{
    let (done, result) = oneshot::channel();
    let (producer, initial_error, lease) = match source {
        Ok((iterator, lease)) => (
            Producer {
                source: Some((iterator, lease.clone())),
                done: Some(done),
            },
            None,
            Some(lease),
        ),
        Err(error) => (
            Producer::<I> {
                source: None,
                done: None,
            },
            Some(error),
            None,
        ),
    };
    let reader = StreamReader::new(&mut *store, producer)?;
    let done = FutureReader::new(store, async move {
        let result = match (initial_error, lease) {
            (Some(error), _) => Err(error),
            (_, Some(lease)) => tokio::select! {
                biased;
                _ = lease.cancelled() => Err(ErrorCode::Access),
                result = result => result.unwrap_or(Err(ErrorCode::Io)),
            },
            _ => unreachable!(),
        };
        wasmtime::error::Ok(result)
    })?;
    Ok((reader, done))
}
