use crossterm::event::{Event as CrosstermEvent, EventStream};
use futures_util::StreamExt;
use tokio::sync::mpsc;

#[derive(Debug)]
pub enum TerminalEvent {
    Crossterm(CrosstermEvent),
}

#[derive(Debug)]
pub struct EventHandler {
    receiver: mpsc::UnboundedReceiver<TerminalEvent>,
}

impl EventHandler {
    pub fn new() -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut reader = EventStream::new();
            loop {
                tokio::select! {
                    _ = sender.closed() => break,
                    event = reader.next() => {
                        match event {
                            Some(Ok(event)) => {
                                let _ = sender.send(TerminalEvent::Crossterm(event));
                            }
                            Some(Err(_)) | None => break,
                        }
                    }
                }
            }
        });
        Self { receiver }
    }

    pub async fn next(&mut self) -> Option<TerminalEvent> {
        self.receiver.recv().await
    }
}
