//! Following a transfer between the server and a file here: each blob's line on stderr, and
//! Ctrl-C dropping it, which leaves nothing done.

use futures_util::{Stream, StreamExt as _};

use crate::cli::job::Interrupted;
use crate::{Error, Event};

/// Drive `stream` to its output, its progress on stderr unless `quiet`. Ctrl-C drops it, and
/// fails with `undone`, what dropping it leaves.
pub(crate) async fn follow<R>(
    stream: impl Stream<Item = Result<Event<R, String>, Error>> + Unpin,
    quiet: bool,
    undone: &'static str,
) -> anyhow::Result<R> {
    tokio::select! {
        output = drain(stream, quiet) => output,
        _ = tokio::signal::ctrl_c() => Err(Interrupted(undone).into()),
    }
}

async fn drain<R>(
    mut stream: impl Stream<Item = Result<Event<R, String>, Error>> + Unpin,
    quiet: bool,
) -> anyhow::Result<R> {
    while let Some(event) = stream.next().await {
        match event? {
            Event::Output(output) => return Ok(output),
            Event::Progress(progress) if !quiet => {
                let count = match progress.total {
                    Some(total) => format!("{}/{total}", progress.progress),
                    None => progress.progress.to_string(),
                };
                eprintln!("[{count}] {}", progress.content.unwrap_or_default());
            }
            Event::Progress(_) => {}
        }
    }
    anyhow::bail!("the transfer ended without saying what it did")
}

#[cfg(test)]
mod tests {
    use futures_util::stream;

    use super::*;
    use crate::Progress;

    fn progress(progress: u64) -> Result<Event<&'static str, String>, Error> {
        Ok(Event::Progress(Progress {
            progress,
            total: Some(2),
            content: Some("blob".to_owned()),
        }))
    }

    fn output(output: &'static str) -> Result<Event<&'static str, String>, Error> {
        Ok(Event::Output(output))
    }

    const ENDED: &str = "the transfer ended without saying what it did";

    #[tokio::test]
    async fn the_output_after_progress_is_the_answer() {
        let events = stream::iter([progress(1), progress(2), output("done")]);
        assert_eq!(drain(events, true).await.unwrap(), "done");
    }

    #[tokio::test]
    async fn the_first_output_is_the_answer() {
        let events = stream::iter([output("first"), output("second")]);
        assert_eq!(drain(events, true).await.unwrap(), "first");
    }

    #[tokio::test]
    async fn a_stream_that_ends_with_no_output_fails() {
        let events = stream::iter([progress(1)]);
        assert_eq!(drain(events, true).await.unwrap_err().to_string(), ENDED);
        let events = stream::iter(Vec::<Result<Event<&str, String>, Error>>::new());
        assert_eq!(drain(events, true).await.unwrap_err().to_string(), ENDED);
    }

    #[tokio::test]
    async fn an_error_ends_the_transfer_before_a_later_output() {
        let events = stream::iter([
            progress(1),
            Err(Error::Client("the blob is gone".into())),
            output("done"),
        ]);
        assert_eq!(
            drain(events, true).await.unwrap_err().to_string(),
            "the blob is gone"
        );
    }
}
