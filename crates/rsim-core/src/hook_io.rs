use std::future::Future;
use std::io;
use std::process::Output;
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};

pub(crate) const HOOK_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) async fn collect_hook_output(
    stdin: Option<impl AsyncWrite + Unpin>,
    input: &[u8],
    wait: impl Future<Output = io::Result<Output>>,
    deadline: Duration,
) -> Result<(io::Result<()>, io::Result<Output>), tokio::time::error::Elapsed> {
    let write = async move {
        if let Some(mut stdin) = stdin {
            stdin.write_all(input).await?;
        }
        Ok(())
    };
    tokio::time::timeout(deadline, async move { tokio::join!(write, wait) }).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    #[tokio::test]
    async fn the_deadline_also_covers_pending_input() {
        let (writer, _reader) = tokio::io::duplex(1);
        let wait = ready(Err(std::io::Error::other("mock process completed")));
        let result = collect_hook_output(Some(writer), b"ok", wait, std::time::Duration::from_millis(5)).await;
        assert!(result.is_err());
    }
}
