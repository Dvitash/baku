//! One ordered control stream. A reader owns the partial frame, so timing
//! out or cancelling a consumer can never lose bytes in the next message.
use crate::{
    Id, random,
    wire::{Message, Reader, Writer},
};
use anyhow::{Result, bail, ensure};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use std::time::Duration;
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{MissedTickBehavior, interval, timeout},
};

pub const HELLO: Duration = Duration::from_secs(5);
pub const HEARTBEAT_MS: u32 = 3000;
pub const LEASE_MS: u32 = 15_000;
pub const BEAT: Duration = Duration::from_millis(HEARTBEAT_MS as u64);

pub(crate) struct Hello {
    pub conn: Connection,
    pub send: SendStream,
    pub recv: RecvStream,
    pub reader: Reader,
    pub writer: Writer,
}

type Outbound = (Message, Option<oneshot::Sender<u64>>);

pub(crate) struct Link {
    pub conn: Connection,
    pub epoch: u64,
    tx: mpsc::Sender<Outbound>,
    rx: mpsc::Receiver<(u64, Message)>,
    _tasks: JoinSet<()>,
}

impl Hello {
    pub async fn new(conn: Connection, initiator: bool) -> Result<Self> {
        let (send, recv) = if initiator {
            conn.open_bi().await?
        } else {
            conn.accept_bi().await?
        };
        send.set_priority(100)?;
        Ok(Self {
            conn,
            send,
            recv,
            reader: Reader::new(),
            writer: Writer::new(),
        })
    }

    pub fn finish(self, epoch: u64) -> Link {
        let Self {
            conn,
            mut send,
            mut recv,
            mut reader,
            mut writer,
        } = self;
        reader.set_epoch(epoch);
        writer.set_epoch(epoch);
        let (tx, mut queue) = mpsc::channel::<Outbound>(8);
        let (deliver, rx) = mpsc::channel(8);
        let mut tasks = JoinSet::new();
        let replies = tx.clone();
        let closing = conn.clone();
        tasks.spawn(async move {
            while let Ok(Ok((seq, msg))) = timeout(BEAT * 3, reader.recv(&mut recv)).await {
                let ok = match msg {
                    Message::Ping { nonce, .. } => replies
                        .try_send((
                            Message::Pong {
                                nonce,
                                active: vec![],
                            },
                            None,
                        ))
                        .is_ok(),
                    Message::Pong { .. } => true,
                    other => deliver.try_send((seq, other)).is_ok(),
                };
                if !ok {
                    break;
                }
            }
            if closing.close_reason().is_none() {
                closing.close(1u32.into(), b"control");
            }
        });
        let closing = conn.clone();
        tasks.spawn(async move {
            let mut heartbeat = interval(BEAT);
            heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
            heartbeat.tick().await;
            loop {
                let (msg,ack) = tokio::select! {
                    item = queue.recv() => match item { Some(item)=>item, None=>break },
                    _ = heartbeat.tick() => (Message::Ping {nonce:u64::from_be_bytes(random()),active:Vec::<Id>::new()},None)
                };
                let Ok(Ok(seq)) = timeout(BEAT, writer.send(&mut send,&msg)).await else { break; };
                if let Some(ack) = ack {let _ = ack.send(seq);}
            }
            if closing.close_reason().is_none() {
                closing.close(1u32.into(), b"control");
            }
        });
        Link {
            conn,
            epoch,
            tx,
            rx,
            _tasks: tasks,
        }
    }
}

impl Link {
    pub async fn send(&self, msg: Message) -> Result<u64> {
        let (ack, receipt) = oneshot::channel();
        ensure!(
            self.tx.try_send((msg, Some(ack))).is_ok(),
            "control backpressure"
        );
        Ok(timeout(BEAT * 2, receipt).await??)
    }

    pub async fn recv(&mut self) -> Result<(u64, Message)> {
        match self.rx.recv().await {
            Some(item) => Ok(item),
            None => bail!("connection closed"),
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        if self.conn.close_reason().is_none() {
            self.conn.close(0u32.into(), b"end");
        }
    }
}
