//! Channels between components.
//!
//! A [`Mailbox`] sends to one driver and wakes it; the driver reads its
//! [`Inbox`] in its next poll. Production and simulation use the same
//! channels: only the [`Waker`] differs (a thread unpark, or a ready mark
//! in the scheduler).
//!
//! These channels may allocate and may take short locks, so the network
//! thread never uses them ([PROF-36]). Its handoffs are the lock-free rings
//! of `media::handle`.

use std::sync::mpsc;
use std::task::Waker;
use std::time::Duration;

/// The sending side of a channel to one driver or one app thread.
#[derive(Debug)]
pub struct Mailbox<T> {
    sender: mpsc::Sender<T>,
    wake: Waker,
}

// A derived Clone would need `T: Clone`.
impl<T> Clone for Mailbox<T> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            wake: self.wake.clone(),
        }
    }
}

impl<T> Mailbox<T> {
    /// Sends `item` and wakes the receiver. Returns false when the receiver
    /// has gone (its driver stopped): the item is dropped.
    pub fn send(&self, item: T) -> bool {
        let sent = self.sender.send(item).is_ok();
        if sent {
            self.wake.wake_by_ref();
        }
        sent
    }
}

/// The receiving side of a channel.
#[derive(Debug)]
pub struct Inbox<T> {
    receiver: mpsc::Receiver<T>,
}

impl<T> Inbox<T> {
    /// The next item, or `None` when none waits. Never blocks.
    pub fn try_recv(&mut self) -> Option<T> {
        self.receiver.try_recv().ok()
    }

    /// The next item, waiting up to `timeout` for it. For app threads only:
    /// a driver never waits. In the simulation nothing arrives while the
    /// caller waits, because the caller is the scheduler's thread.
    pub fn recv_timeout(&mut self, timeout: Duration) -> Option<T> {
        self.receiver.recv_timeout(timeout).ok()
    }
}

/// A channel whose mailbox wakes `wake`. Use [`Waker::noop`] for an inbox
/// that an app thread reads with [`Inbox::recv_timeout`].
pub fn channel<T>(wake: Waker) -> (Mailbox<T>, Inbox<T>) {
    let (sender, receiver) = mpsc::channel();
    (Mailbox { sender, wake }, Inbox { receiver })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;

    use super::*;

    struct Count(AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Each send wakes the receiver once; a send to a dropped inbox does
    /// not.
    #[test]
    fn send_wakes_the_receiver() {
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let (mailbox, mut inbox) = channel(Waker::from(Arc::clone(&count)));
        assert!(mailbox.clone().send(1));
        assert!(mailbox.send(2));
        assert_eq!(
            (inbox.try_recv(), inbox.try_recv(), inbox.try_recv()),
            (Some(1), Some(2), None)
        );
        drop(inbox);
        assert!(!mailbox.send(3));
        assert_eq!(count.0.load(Ordering::Relaxed), 2);
    }
}
