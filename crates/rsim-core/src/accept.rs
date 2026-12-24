use anyhow::{Context, Result};
use std::net::SocketAddr;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

type Connection = (std::net::TcpStream, SocketAddr);

pub(crate) struct AcceptThread {
    connections: UnboundedReceiver<Connection>,
    addr: SocketAddr,
}

impl AcceptThread {
    // INVARIANT: macOS queues 128 unaccepted connections and resets the rest, so accepting never waits for episode work.
    pub(crate) fn start(listener: TcpListener) -> Result<Self> {
        let addr = listener.local_addr()?;
        let listener = listener.into_std()?;
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().context("start the accept runtime")?;
        let (accepted, connections) = unbounded_channel();
        std::thread::Builder::new()
            .name("rsim-accept".to_string())
            .spawn(move || runtime.block_on(accept_all(listener, accepted)))
            .context("start the accept thread")?;
        Ok(Self { connections, addr })
    }
}

async fn accept_all(listener: std::net::TcpListener, accepted: UnboundedSender<Connection>) {
    let Ok(listener) = TcpListener::from_std(listener) else { return };
    loop {
        let connection = tokio::select! {
            () = accepted.closed() => return,
            connection = listener.accept() => connection,
        };
        match connection.and_then(|(stream, peer)| Ok((stream.into_std()?, peer))) {
            Ok(connection) => drop(accepted.send(connection)),
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
        }
    }
}

impl axum::serve::Listener for AcceptThread {
    type Io = TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (TcpStream, SocketAddr) {
        while let Some((stream, peer)) = self.connections.recv().await {
            if let Ok(stream) = TcpStream::from_std(stream) {
                return (stream, peer);
            }
        }
        std::future::pending().await
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.addr)
    }
}
