pub(crate) mod sandbox;

pub(crate) use crate::sandbox::RendererSandbox;

const INBOX_CAPACITY: usize = 256;

const OUTBOX_CONTROL_CAPACITY: usize = 256;

const OUTBOX_DATA_CAPACITY: usize = 4096;

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use renderer::{DialCancellation, DialCompletion, DialRequest, Stop};
use tokio::sync::Notify;

use crate::exchange::{self, BlockingClient, Frame, RequestId};
use crate::link::process::channel::{FrameKind, decode_control, read_frame, write_frame};
use crate::renderer_session::{HostClient, Session};
use crate::wire::{
    BrowserCall, FromRenderer, HostNotice, NetworkCall, RendererAssignmentId, RendererNotice,
    RendererReply, ServiceCall, ServiceReply, ToRenderer,
};

pub fn serve(sandbox: RendererSandbox) -> io::Result<()> {
    #[cfg(unix)]
    let (input, mut output) = endpoint()?;
    #[cfg(not(unix))]
    let (input, mut output) = endpoint();
    let font_dirs = renderer::preload_system_fonts();
    match sandbox {
        RendererSandbox::Enabled => {
            if let Err(error) = sandbox::engage(&font_dirs) {
                send_startup_failed(&mut output, &error.to_string());
                return Err(error);
            }
        }
        RendererSandbox::Disabled => {
            logging::warn!(
                target: "renderer::sandbox",
                "renderer OS sandbox disabled via --no-sandbox"
            );
        }
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            send_startup_failed(&mut output, &error.to_string());
            return Err(error);
        }
    };
    let (reader, writer) = runtime.block_on(serve_async(input, output));
    writer
        .join()
        .map_err(|_| io::Error::other("writer panicked"))??;
    reader
        .join()
        .map_err(|_| io::Error::other("reader panicked"))?
}

fn send_startup_failed(output: &mut Box<dyn Write + Send>, message: &str) {
    let notice: FromRenderer = Frame::Notify(RendererNotice::StartupFailed {
        message: message.to_owned(),
    });
    let _ = crate::link::process::channel::write_control(output, &notice);
    let _ = output.flush();
}

async fn serve_async(
    input: Box<dyn Read + Send>,
    output: Box<dyn Write + Send>,
) -> (
    thread::JoinHandle<io::Result<()>>,
    thread::JoinHandle<io::Result<()>>,
) {
    let (command_tx, command_rx) = exchange::pair(INBOX_CAPACITY, INBOX_CAPACITY);
    let (out_tx, out_rx) = exchange::blocking_pair(OUTBOX_CONTROL_CAPACITY, OUTBOX_DATA_CAPACITY);
    let stop = Arc::new(Stop::new());
    let wake = Arc::new(Notify::new());
    let writer_stop = Arc::clone(&stop);
    let writer_wake = Arc::clone(&wake);
    let writer_commands = command_tx.clone();
    let writer = thread::spawn(move || {
        let result = write_messages(&out_rx, output);
        if result.is_err() {
            writer_stop.request();
            writer_wake.notify_one();
            let shutdown = Frame::Notify(HostNotice::Shutdown);
            let _ = writer_commands.try_send(shutdown);
        }
        result
    });
    let client = Arc::new(BlockingClient::new(out_tx.clone()));
    let _ready = out_tx.try_send(Frame::Notify(RendererNotice::Ready));
    logging::info!(target: "renderer", "ready");
    let reader_client = Arc::clone(&client);
    let reader_stop = Arc::clone(&stop);
    let reader_wake = Arc::clone(&wake);
    let reader = thread::spawn(move || {
        read_messages(
            input,
            &command_tx,
            &reader_client,
            &reader_stop,
            &reader_wake,
        )
    });
    let client: Arc<dyn HostClient> = Arc::new(ProcessHostClient::new(client));
    run(command_rx, &out_tx, client, &stop, Arc::clone(&wake)).await;
    drop(out_tx);
    (reader, writer)
}

#[cfg(unix)]
fn endpoint() -> io::Result<(Box<dyn Read + Send>, Box<dyn Write + Send>)> {
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    let descriptor = std::io::stdin().as_fd().try_clone_to_owned()?;
    let stream = UnixStream::from(descriptor);
    let input = stream.try_clone()?;
    Ok((Box::new(input), Box::new(stream)))
}

#[cfg(not(unix))]
fn endpoint() -> (Box<dyn Read + Send>, Box<dyn Write + Send>) {
    (Box::new(std::io::stdin()), Box::new(std::io::stdout()))
}

fn read_messages(
    mut input: Box<dyn Read + Send>,
    command_tx: &exchange::Sender<ToRenderer>,
    client: &Arc<ServiceClient>,
    stop: &Arc<Stop>,
    wake: &Arc<Notify>,
) -> io::Result<()> {
    let mut buffer = Vec::new();
    let mut greeted = false;
    let mut status = Ok(());
    loop {
        let frame = match read_frame(&mut input, &mut buffer) {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(error) => {
                logging::error!(target: "renderer::ipc", "bad host message: {error}");
                status = Err(error);
                break;
            }
        };
        let message = match frame.kind {
            FrameKind::Control => match decode_control::<ToRenderer>(&buffer) {
                Ok(message) => message,
                Err(error) => {
                    logging::error!(target: "renderer::ipc", "bad host message: {error}");
                    break;
                }
            },
            FrameKind::RequestChunk => Frame::RequestChunk {
                id: RequestId::new(frame.request),
                bytes: buffer.clone(),
            },
            FrameKind::ResponseChunk => Frame::ResponseChunk {
                id: RequestId::new(frame.request),
                bytes: buffer.clone(),
            },
        };
        if !greeted {
            match message {
                Frame::Notify(HostNotice::Hello { identity }) => {
                    greeted = true;
                    if command_tx
                        .try_send(Frame::Notify(HostNotice::Hello { identity }))
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
                Frame::Reply { id, body } => {
                    client.deliver(id, body);
                    continue;
                }
                _ => {
                    logging::error!(target: "renderer::ipc", "message before handshake");
                    break;
                }
            }
        }
        if !route_message(message, command_tx, client) {
            break;
        }
    }
    stop.request();
    wake.notify_one();
    client.close();
    let _result = command_tx.try_send(Frame::Notify(HostNotice::Shutdown));
    status
}

fn route_message(
    message: ToRenderer,
    command_tx: &exchange::Sender<ToRenderer>,
    client: &Arc<ServiceClient>,
) -> bool {
    match message {
        Frame::Notify(HostNotice::Hello { .. }) => {
            logging::error!(target: "renderer::ipc", "duplicate handshake");
            false
        }
        Frame::Notify(HostNotice::Shutdown) => {
            let _result = command_tx.try_send(message);
            false
        }
        Frame::Reply { id, body } => {
            client.deliver(id, body);
            true
        }
        Frame::Notify(HostNotice::StorageEvent { .. } | HostNotice::BroadcastMessage { .. }) => {
            command_tx.try_send_lossy(message).is_ok()
        }
        _ => command_tx.try_send(message).is_ok(),
    }
}

fn write_messages(
    rx: &exchange::BlockingReceiver<FromRenderer>,
    mut output: Box<dyn Write + Send>,
) -> io::Result<()> {
    while let Some(message) = rx.recv() {
        match message {
            Frame::RequestChunk { id, bytes } => {
                write_frame(&mut output, FrameKind::RequestChunk, id.get(), &bytes)?;
            }
            Frame::ResponseChunk { id, bytes } => {
                write_frame(&mut output, FrameKind::ResponseChunk, id.get(), &bytes)?;
            }
            _ => crate::link::process::channel::write_control(&mut output, &message)?,
        }
    }
    Ok(())
}

pub(crate) type ServiceClient =
    BlockingClient<BrowserCall, RendererReply, RendererNotice, ServiceReply>;

struct ProcessHostClient {
    client: Arc<ServiceClient>,
}

impl ProcessHostClient {
    fn new(client: Arc<ServiceClient>) -> Self {
        Self { client }
    }
}

impl HostClient for ProcessHostClient {
    fn call(&self, assignment: RendererAssignmentId, call: ServiceCall) -> Option<ServiceReply> {
        self.client.call(BrowserCall { assignment, call }).ok()
    }

    fn start_dial(
        &self,
        assignment: RendererAssignmentId,
        request: DialRequest,
        completion: DialCompletion,
    ) -> DialCancellation {
        let id = self.client.call_with(
            BrowserCall {
                assignment,
                call: ServiceCall::Network(NetworkCall::Dial(Box::new(request))),
            },
            move |reply| match reply {
                Ok(ServiceReply::Dial(outcome)) => completion(*outcome),
                Ok(_) | Err(_) => completion(Err(renderer::DialFailure::Connect)),
            },
        );
        let client = Arc::clone(&self.client);
        Box::new(move || {
            if let Some(id) = id {
                let _call = client.call_with(
                    BrowserCall {
                        assignment,
                        call: ServiceCall::Network(NetworkCall::CancelDial { id }),
                    },
                    |_| {},
                );
            }
        })
    }
}

async fn run(
    mut inbox: exchange::Receiver<ToRenderer>,
    outbox: &exchange::BlockingSender<FromRenderer>,
    client: Arc<dyn HostClient>,
    stop: &Arc<Stop>,
    wake: Arc<Notify>,
) {
    let mut session = Session::new(Arc::clone(stop), Arc::clone(&wake), client);
    let mut out = |message| outbox.try_send(message).is_ok();
    loop {
        if stop.is_set() {
            stop.request();
            break;
        }
        let pumped = session.pump(Instant::now(), &mut out, true);
        if pumped.failed {
            stop.request();
            break;
        }
        if pumped.ran {
            tokio::task::yield_now().await;
            match poll_inbox(&mut inbox).await {
                Polled::Empty => {}
                Polled::Received(received) => {
                    if !session.handle(*received, &mut out) {
                        stop.request();
                        break;
                    }
                }
            }
        } else {
            let deadline = pumped.next_deadline;
            tokio::select! {
                received = inbox.recv() => {
                    if !session.handle(received, &mut out) {
                        stop.request();
                        break;
                    }
                }
                () = wake.notified() => {}
                () = wait_for_deadline(deadline) => {}
            }
        }
    }
    session.shutdown();
}

enum Polled {
    Empty,
    Received(Box<Option<ToRenderer>>),
}

async fn poll_inbox(inbox: &mut exchange::Receiver<ToRenderer>) -> Polled {
    tokio::select! {
        biased;
        received = inbox.recv() => Polled::Received(Box::new(received)),
        () = std::future::ready(()) => Polled::Empty,
    }
}

async fn wait_for_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => rt::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}
