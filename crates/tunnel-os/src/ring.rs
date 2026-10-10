//! A lock-free ring of datagrams between one producer thread and one
//! consumer thread ([PROF-36]). Each slot owns a fixed window of bytes, so
//! a receive writes straight into the windows of the free slots and the
//! consumer reads each datagram where it lies: no copy on either side.
//!
//! Slot k of the queue order (the k-th datagram queued, and popped) uses
//! window k mod the capacity. The producer touches only free slots and the
//! consumer only queued ones; each hand-over is a release store of the tail
//! (queued) or the head (freed) that the other side loads with acquire.

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Makes a ring of `slots` datagrams of up to `window` bytes each, and its
/// two ends. Allocates `slots × window` zeroed bytes once; nothing after.
///
/// # Panics
///
/// When `slots` or `window` is 0, or the bytes do not fit in memory.
pub fn datagram_ring<M: Copy + Send>(slots: usize, window: usize) -> (Producer<M>, Consumer<M>) {
    assert!(slots > 0 && window > 0, "a ring needs slots and windows");
    let bytes = slots
        .checked_mul(window)
        .expect("ring size overflows usize");
    let shared = Arc::new(Shared {
        bytes: (0..bytes).map(|_| UnsafeCell::new(0)).collect(),
        meta: (0..slots)
            .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
            .collect(),
        window,
        capacity: slots,
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
    });
    (
        Producer {
            shared: Arc::clone(&shared),
            tail: 0,
            lent: 0,
            queued: 0,
            next: 0,
        },
        Consumer { shared, head: 0 },
    )
}

/// The length and metadata of a slot; written while the slot is queued.
type Meta<M> = UnsafeCell<MaybeUninit<(usize, M)>>;

/// The state that both ends share. Positions run in [0, 2 × capacity), so
/// a full ring and an empty one differ.
struct Shared<M> {
    /// Window i is bytes `i × window .. (i + 1) × window`.
    bytes: Box<[UnsafeCell<u8>]>,
    /// The length and metadata of each slot.
    meta: Box<[Meta<M>]>,
    window: usize,
    capacity: usize,
    /// The next slot to pop: written by the consumer only.
    head: AtomicUsize,
    /// The next slot to queue: written by the producer only.
    tail: AtomicUsize,
}

// SAFETY: the producer reads and writes only the windows and metadata of
// free slots (from the tail up to the head + capacity), the consumer only
// those of queued slots (from the head up to the tail). The producer
// publishes a slot with a release store of the tail after writing it, and
// the consumer frees one with a release store of the head after reading
// it; each side loads the other's position with acquire before it touches
// a slot, so no slot is accessed by both at once. `M: Send` moves between
// the threads; the rest is plain bytes and atomics.
unsafe impl<M: Send> Sync for Shared<M> {}

impl<M> Shared<M> {
    /// The slot of a position.
    fn index(&self, position: usize) -> usize {
        if position < self.capacity {
            position
        } else {
            position - self.capacity
        }
    }

    /// The position `by` (at most the capacity) after `position`.
    fn advance(&self, position: usize, by: usize) -> usize {
        let next = position + by;
        if next < 2 * self.capacity {
            next
        } else {
            next - 2 * self.capacity
        }
    }

    /// Slots from `head` to `tail`: the queued ones.
    fn queued(&self, head: usize, tail: usize) -> usize {
        if tail >= head {
            tail - head
        } else {
            tail + 2 * self.capacity - head
        }
    }

    /// The first byte of window `index` (below the capacity). The pointer
    /// comes from the whole byte slice, so it may span the window.
    fn window(&self, index: usize) -> *mut u8 {
        UnsafeCell::raw_get(self.bytes.as_ptr().wrapping_add(index * self.window))
    }
}

/// The producer end. [`Self::windows`] lends the free windows to a
/// receive, then [`Self::queue`] queues what they received; [`Self::push`]
/// copies a datagram in.
pub struct Producer<M> {
    shared: Arc<Shared<M>>,
    /// The local copy of the tail.
    tail: usize,
    /// Free windows that the last [`Self::windows`] lent, from its tail.
    lent: usize,
    /// Slots queued since then.
    queued: usize,
    /// The lowest window index that [`Self::queue`] still takes.
    next: usize,
}

impl<M: Copy> Producer<M> {
    /// The free slots. The consumer frees more at any time.
    pub fn free(&self) -> usize {
        let head = self.shared.head.load(Ordering::Acquire);
        self.shared.capacity - self.shared.queued(head, self.tail)
    }

    /// The slots of the ring.
    pub fn capacity(&self) -> usize {
        self.shared.capacity
    }

    /// The windows of the free slots, in queue order, for one receive
    /// straight into them. Window `i` of this call is queued with
    /// [`Self::queue`] `(i, ..)`; a window that is not queued stays free.
    pub fn windows(&mut self) -> impl Iterator<Item = &mut [u8]> + '_ {
        self.lent = self.free();
        self.queued = 0;
        self.next = 0;
        let shared = &*self.shared;
        let tail = self.tail;
        (0..self.lent).map(move |k| {
            let index = shared.index(shared.advance(tail, k));
            // SAFETY: the slot is free (k < the free slots), so only this
            // producer touches its window, and each k gives another window.
            // The iterator borrows the producer mutably, so nothing else
            // reaches the windows until it and every window are dropped.
            unsafe { std::slice::from_raw_parts_mut(shared.window(index), shared.window) }
        })
    }

    /// The free windows that the last [`Self::windows`] lent.
    pub fn lent(&self) -> usize {
        self.lent
    }

    /// Queues the first `len` bytes of window `index` of the last
    /// [`Self::windows`], with `meta`. Indices go up from call to call;
    /// windows skipped between them stay free, and the bytes move down
    /// into the next slot's window. False (and nothing queued) for an
    /// index that was not lent or is not above the last one queued.
    pub fn queue(&mut self, index: usize, len: usize, meta: M) -> bool {
        if index < self.next || index >= self.lent {
            return false;
        }
        let len = len.min(self.shared.window);
        let to = self.shared.index(self.tail);
        let ahead = index - self.queued;
        if ahead > 0 {
            let from = self.shared.index(self.shared.advance(self.tail, ahead));
            // SAFETY: both windows belong to free slots that this call's
            // `windows` lent (ahead < lent − queued), and they differ
            // (0 < ahead < capacity), so the ranges do not overlap.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.shared.window(from),
                    self.shared.window(to),
                    len,
                );
            }
        }
        self.publish(to, len, meta);
        self.queued += 1;
        self.next = index + 1;
        true
    }

    /// Copies `data` (up to a window) into the next free slot and queues it
    /// with `meta`. False when the ring is full. Ends the last lending.
    pub fn push(&mut self, data: &[u8], meta: M) -> bool {
        self.lent = 0;
        if self.free() == 0 {
            return false;
        }
        let len = data.len().min(self.shared.window);
        let to = self.shared.index(self.tail);
        // SAFETY: the tail slot is free, so only this producer touches its
        // window, and `data` cannot be one of the ring's windows: those are
        // lent only while the producer is borrowed by `windows`.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), self.shared.window(to), len);
        }
        self.publish(to, len, meta);
        true
    }

    /// Writes the metadata of the tail slot and hands the slot over.
    fn publish(&mut self, index: usize, len: usize, meta: M) {
        // SAFETY: the tail slot is free: only this producer touches it.
        unsafe {
            (*self.shared.meta[index].get()).write((len, meta));
        }
        self.tail = self.shared.advance(self.tail, 1);
        self.shared.tail.store(self.tail, Ordering::Release);
    }
}

/// The consumer end.
pub struct Consumer<M> {
    shared: Arc<Shared<M>>,
    /// The local copy of the head.
    head: usize,
}

impl<M: Copy> Consumer<M> {
    /// The slot, length and metadata of the next queued datagram, if any.
    fn next(&self) -> Option<(usize, usize, M)> {
        let tail = self.shared.tail.load(Ordering::Acquire);
        if tail == self.head {
            return None;
        }
        let index = self.shared.index(self.head);
        // SAFETY: the slot is queued (the acquire load saw the producer's
        // release of it), so the producer wrote its metadata and does not
        // touch it until the head passes it.
        let (len, meta) = unsafe { (*self.shared.meta[index].get()).assume_init_read() };
        Some((index, len, meta))
    }

    /// The metadata of the next queued datagram, if any.
    pub fn peek(&self) -> Option<M> {
        self.next().map(|(_, _, meta)| meta)
    }

    /// Lends the next queued datagram to `take` where it lies, then frees
    /// its slot. `None` when none is queued.
    pub fn pop_with<R>(&mut self, take: impl FnOnce(M, &[u8]) -> R) -> Option<R> {
        let (index, len, meta) = self.next()?;
        // SAFETY: as in `next`, the slot is queued: its window holds `len`
        // written bytes (at most a window), which only this consumer reads
        // until it frees the slot below, after `take` returned.
        let bytes =
            unsafe { std::slice::from_raw_parts(self.shared.window(index).cast_const(), len) };
        let result = take(meta, bytes);
        self.head = self.shared.advance(self.head, 1);
        self.shared.head.store(self.head, Ordering::Release);
        Some(result)
    }

    /// True when no datagram is queued.
    pub fn is_empty(&self) -> bool {
        self.shared.tail.load(Ordering::Acquire) == self.head
    }
}

impl<M> std::fmt::Debug for Producer<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Producer")
            .field("capacity", &self.shared.capacity)
            .field("tail", &self.tail)
            .finish_non_exhaustive()
    }
}

impl<M> std::fmt::Debug for Consumer<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Consumer")
            .field("capacity", &self.shared.capacity)
            .field("head", &self.head)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pop(consumer: &mut Consumer<u32>) -> Option<(u32, Vec<u8>)> {
        consumer.pop_with(|meta, bytes| (meta, bytes.to_vec()))
    }

    /// Order, lengths, metadata and a full ring that refuses a push and
    /// keeps the queued datagrams, across many wraps of the ring.
    #[test]
    fn pushes_keep_order_and_a_full_ring_refuses() {
        let (mut producer, mut consumer) = datagram_ring::<u32>(3, 8);
        assert_eq!(pop(&mut consumer), None);
        let mut sequence = 0_u32;
        for round in 0..50_u8 {
            let queued = 1 + u32::from(round) % 3;
            let length = |k: u32| usize::try_from((sequence + k) % 10).unwrap();
            for k in 0..queued {
                assert!(producer.push(&vec![round; length(k)], sequence + k));
            }
            if queued == 3 {
                assert!(!producer.push(&[9], 99));
                assert_eq!(producer.free(), 0);
            }
            assert_eq!(consumer.peek(), Some(sequence));
            for k in 0..queued {
                let expect = vec![round; length(k).min(8)];
                assert_eq!(pop(&mut consumer), Some((sequence + k, expect)));
            }
            assert!(consumer.is_empty());
            assert_eq!(producer.free(), 3);
            sequence += queued;
        }
    }

    /// A receive into the lent windows: skipped windows stay free, the
    /// bytes after a skip move down, and an index that was not lent or not
    /// above the last one is refused.
    #[test]
    fn queued_windows_skip_and_move_down() {
        let (mut producer, mut consumer) = datagram_ring::<u32>(4, 4);
        assert!(producer.push(&[1, 1], 1));
        for (i, window) in (10_u8..).zip(producer.windows()) {
            window.fill(i);
        }
        assert_eq!(producer.lent(), 3);
        assert!(producer.queue(1, 3, 11));
        assert!(!producer.queue(1, 3, 12), "the same index twice");
        assert!(!producer.queue(0, 3, 10), "an earlier index");
        assert!(!producer.queue(3, 3, 13), "not lent");
        assert!(producer.queue(2, 4, 12));
        assert_eq!(producer.free(), 1);
        assert_eq!(pop(&mut consumer), Some((1, vec![1, 1])));
        assert_eq!(pop(&mut consumer), Some((11, vec![11; 3])));
        assert_eq!(pop(&mut consumer), Some((12, vec![12; 4])));
        assert_eq!(pop(&mut consumer), None);
        // A push ends the lending.
        assert_eq!(producer.windows().count(), 4);
        assert!(producer.push(&[7], 7));
        assert!(!producer.queue(1, 1, 8));
        assert_eq!(pop(&mut consumer), Some((7, vec![7])));
    }

    /// Two threads: the producer queues through windows (dropping every
    /// third window) and pushes, the consumer checks every datagram's order
    /// and bytes while the ring wraps thousands of times.
    #[test]
    fn threads_hand_over_every_datagram_intact() {
        const COUNT: u32 = 200_000;
        fn bytes(sequence: u32) -> Vec<u8> {
            let [a, b, c, d] = sequence.to_le_bytes();
            [a, b, c, d].repeat(usize::try_from(sequence % 9).unwrap())
        }
        let (mut producer, mut consumer) = datagram_ring::<u32>(16, 32);
        let writer = std::thread::spawn(move || {
            let mut sequence = 0;
            while sequence < COUNT {
                if sequence % 7 == 0 {
                    sequence += u32::from(producer.push(&bytes(sequence), sequence));
                    continue;
                }
                let mut plan = Vec::new();
                let mut next = sequence;
                for (i, window) in producer.windows().take(5).enumerate() {
                    if i % 3 == 1 || next >= COUNT {
                        window.fill(0xee);
                        continue;
                    }
                    let data = bytes(next);
                    window[..data.len()].copy_from_slice(&data);
                    plan.push((i, data.len(), next));
                    next += 1;
                }
                for (i, len, value) in plan {
                    assert!(producer.queue(i, len, value));
                }
                sequence = next;
                std::thread::yield_now();
            }
        });
        let mut expected = 0;
        while expected < COUNT {
            match pop(&mut consumer) {
                Some((meta, data)) => {
                    assert_eq!((meta, data), (expected, bytes(expected)));
                    expected += 1;
                }
                None => std::thread::yield_now(),
            }
        }
        writer.join().unwrap();
        assert!(consumer.is_empty());
    }
}
