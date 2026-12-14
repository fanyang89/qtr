//! The async transport queues work for the thread that opened the pool.
use std::{
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
};
use tokio::sync::{mpsc, oneshot};
pub use tonic::Status;
use tonic::{Request, Response, transport::Server};

tonic::include_proto!("qtr.storage.v1");

type Result<T> = std::result::Result<T, Status>;

struct Service(mpsc::Sender<Call>);
struct Call(Operation, oneshot::Sender<Result<Inventory>>);

impl Service {
    async fn submit(&self, op: Operation) -> Result<Inventory> {
        let (tx, rx) = oneshot::channel();
        self.0
            .try_send(Call(op, tx))
            .map_err(|_| Status::resource_exhausted("control queue full"))?;
        rx.await.map_err(|_| Status::unavailable("pool stopping"))?
    }
}

macro_rules! operations {
    ($($method:ident: $variant:ident($input:ty)),*) => {
        pub enum Operation {
            List,
            $($variant($input),)*
        }

        #[tonic::async_trait]
        impl storage_server::Storage for Service {
            async fn list(&self, _: Request<Empty>) -> Result<Response<Inventory>> {
                self.submit(Operation::List).await.map(Response::new)
            }
            $(async fn $method(&self, req: Request<$input>) -> Result<Response<Empty>> {
                self.submit(Operation::$variant(req.into_inner())).await?;
                Ok(Response::new(Empty {}))
            })*
        }

        pub fn call(path: &Path, op: Operation) -> Result<Option<Inventory>> {
            runtime()?.block_on(async {
                let path = path.to_str().ok_or_else(|| Status::invalid_argument("non-UTF8 control path"))?;
                let mut client = storage_client::StorageClient::connect(format!("unix:{path}"))
                    .await.map_err(|e| Status::unavailable(format!("{path}: {e}")))?;
                match op {
                    Operation::List => return Ok(Some(client.list(Empty {}).await?.into_inner())),
                    $(Operation::$variant(req) => { client.$method(req).await?; })*
                }
                Ok(None)
            })
        }
    }
}

operations! {
    create: Create(Resize), grow: Grow(Resize), snapshot: Snapshot(CopyVolume),
    clone_volume: Clone(CopyVolume), rollback: Rollback(CopyVolume),
    delete: Delete(VolumeName), export: Export(VolumeName), unexport: Unexport(VolumeName)
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn serve(
    listener: UnixListener,
    stop: UnixStream,
    mut handle: impl FnMut(Operation) -> Result<Inventory>,
) -> Result<()> {
    listener.set_nonblocking(true)?;
    stop.set_nonblocking(true)?;
    runtime()?.block_on(async {
        let stop = tokio::net::UnixStream::from_std(stop)?;
        let listener = tokio::net::UnixListener::from_std(listener)?;
        let (tx, mut rx) = mpsc::channel(32);
        let service =
            storage_server::StorageServer::new(Service(tx)).max_decoding_message_size(4096);
        let server = Server::builder()
            .add_service(service)
            .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener));
        tokio::pin!(server);
        loop {
            tokio::select! {
                biased;
                result = stop.readable() => return Ok(result?),
                result = &mut server => return result.map_err(|e| Status::internal(e.to_string())),
                Some(Call(op, reply)) = rx.recv() => {
                    if !reply.is_closed() {
                        let _ = reply.send(handle(op));
                    }
                }
            }
        }
    })
}
