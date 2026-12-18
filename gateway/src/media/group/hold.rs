//! Reserve a total seat count on the same authenticated connection as
//! the mirror. Only the room task reads or writes the framed stream.
use super::{MAX, transport};
use std::io;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, oneshot},
};

pub(crate) const FLAG: u8 = 0x80;
const REQUEST: u8 = 5;
type Pending = (u64, oneshot::Sender<u8>);

#[derive(Clone)]
pub(crate) struct GroupHold(mpsc::Sender<Pending>);

impl GroupHold {
    pub(crate) async fn reserve(&self, seats: u8) -> io::Result<()> {
        if !(1..=MAX).contains(&usize::from(seats)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let tag = (rand::random::<u64>() << 8) | u64::from(seats);
        let (reply, done) = oneshot::channel();
        self.0.try_send((tag, reply)).map_err(|_| super::lost())?;
        super::status(done.await.map_err(|_| super::lost())?)
    }
}

pub(super) struct Control {
    pub sender: GroupHold,
    rx: mpsc::Receiver<Pending>,
    pending: Option<Pending>,
}

impl Control {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel(1);
        Self {
            sender: GroupHold(tx),
            rx,
            pending: None,
        }
    }

    // Only race the cancellation-safe first byte. Once a record starts,
    // finish it before servicing another request. The surrounding snapshot
    // deadline bounds both directions, including a partial TLS write.
    pub async fn header(&mut self, socket: &mut transport::Connection) -> io::Result<u8> {
        if self.pending.is_none() {
            tokio::select! {
                biased;
                byte = socket.read_u8() => return byte,
                Some((tag, reply)) = self.rx.recv() => {
                    if !reply.is_closed() {
                        let mut packet = [0; 10];
                        packet[1] = REQUEST;
                        packet[2..].copy_from_slice(&tag.to_be_bytes());
                        socket.write_all(&packet).await?;
                        self.pending = Some((tag, reply));
                    }
                }
            }
        }
        socket.read_u8().await
    }

    pub fn complete(&mut self, tag: u64, code: u8) -> io::Result<()> {
        let Some((_, reply)) = self.pending.take_if(|(sent, _)| *sent == tag) else {
            return Err(io::Error::other("unexpected room reservation reply"));
        };
        // Cancellation leaves the old reply on the wire. Consume it here
        // without granting the next caller the previous reservation.
        let _ = reply.send(code);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reservation_checks_nonce_count_and_status_even_after_cancellation() {
        let mut control = Control::new();
        let handle = control.sender.clone();
        for invalid in [0, 101] {
            assert!(handle.reserve(invalid).await.is_err());
        }
        let (reply, old) = oneshot::channel();
        control.pending = Some((0x102, reply));
        drop(old);
        assert!(control.complete(0x103, 0).is_err());
        assert!(control.complete(0x202, 0).is_err());
        control.complete(0x102, 0).unwrap();
        for status in [3, 2, 1, 0] {
            let request = handle.reserve(2);
            let receiver = async {
                let (tag, sender) = control.rx.recv().await.unwrap();
                assert_eq!(tag as u8, 2);
                control.pending = Some((tag, sender));
                assert!(control.complete(tag ^ 0x100, 0).is_err());
                control.complete(tag, status).unwrap();
                assert!(control.complete(tag, 0).is_err());
            };
            let (result, ()) = tokio::join!(request, receiver);
            assert_eq!(result.is_ok(), status == 0);
        }
    }
}
