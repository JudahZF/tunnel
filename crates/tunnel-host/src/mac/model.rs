//! A model of the PL MAC's PTP timestamps for the simulation.
//!
//! [`WithMac`] wraps a device's PTP driver. When an event message leaves
//! or arrives on one of its event sockets, the model makes the MAC's
//! timestamp record from the fabric clock model
//! ([`crate::ptp::fabric::model::SharedBridge`]) at that host instant, and
//! runs the record and an Ethernet/IPv4/UDP frame of the message through
//! the real matchers ([`super::matcher`]) into the real table
//! ([`super::timestamps`]), as the bridge does on the board. The capture
//! has no quantization, PHY latency or asymmetry.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU8;
use std::sync::{Arc, Mutex, MutexGuard};

use tunnel_types::{Dscp, Instant, Path};

use super::frame::EventKey;
use super::matcher::{RxMatcher, TxMatcher};
use super::record::TimestampRecord;
use super::timestamps::HardwareTimestamps;
use crate::driver::{Driver, Period};
use crate::net::{
    BindAt, BindSpec, Interfaces, Memberships, Net, NetError, ReaderStats, Received, SocketId,
};
use crate::ptp::fabric::model::SharedBridge;
use crate::ptp_clock::PtpClock;

/// The PTP event port that the MAC timestamps (`tunnel_mac_parse`).
const EVENT_PORT: u16 = 319;

/// An Ethernet/IPv4/UDP frame to port 319 around `message`.
fn frame(message: &[u8]) -> Vec<u8> {
    let mut frame = vec![
        0x01, 0x00, 0x5e, 0x00, 0x01, 0x81, 0x02, 0, 0, 0, 0, 1, 0x08, 0x00,
    ];
    let udp = u16::try_from(8 + message.len()).unwrap_or(u16::MAX);
    frame.extend_from_slice(&[0x45, 0xb8]);
    frame.extend_from_slice(&udp.saturating_add(20).to_be_bytes());
    frame.extend_from_slice(&[0, 0, 0x40, 0, 1, 17, 0, 0, 192, 168, 1, 1, 224, 0, 1, 129]);
    frame.extend_from_slice(&[0x01, 0x3f, 0x01, 0x3f]);
    frame.extend_from_slice(&udp.to_be_bytes());
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(message);
    frame
}

struct Port {
    rx: RxMatcher,
    tx: TxMatcher,
    rx_index: u32,
    tx_index: u32,
}

struct Mac {
    fabric: SharedBridge,
    timestamps: HardwareTimestamps,
    ports: [Port; 2],
    /// Event sockets and their path.
    event_sockets: Vec<(SocketId, Path)>,
    lose_rx_records: bool,
}

impl Mac {
    fn path(&self, socket: SocketId) -> Option<Path> {
        self.event_sockets
            .iter()
            .find(|(id, _)| *id == socket)
            .map(|(_, path)| *path)
    }

    /// The record that the MAC makes at host time `mono`; none before the
    /// fabric clock has a time (captures need initialized local time).
    fn record(
        &self,
        mono: Instant,
        path: Path,
        key: EventKey,
        index: u32,
    ) -> Option<TimestampRecord> {
        let ns = self.fabric.ns_at(mono)?;
        Some(TimestampRecord {
            seconds: u64::try_from(ns.div_euclid(1_000_000_000)).ok()?,
            nanoseconds: u32::try_from(ns.rem_euclid(1_000_000_000)).ok()?,
            fraction: 0,
            valid: self.fabric.time_valid(),
            index,
            media: false,
            sequence_id: key.sequence_id,
            message_type: key.message_type,
            path,
            source: key.source,
            epoch: 0,
            timeline: self.fabric.timeline(),
        })
    }

    fn sent(&mut self, socket: SocketId, message: &[u8], at: Instant) {
        let (Some(path), Some(key)) = (self.path(socket), EventKey::of_message(message)) else {
            return;
        };
        let port = usize::from(path == Path::B);
        let index = self.ports[port].tx_index;
        self.ports[port].tx_index = index.wrapping_add(1);
        self.ports[port].tx.frame(index, &frame(message));
        if let Some(record) = self.record(at, path, key, index)
            && let Some(matched) = self.ports[port].tx.record(&record)
        {
            self.timestamps.publish_tx(matched);
        }
    }

    fn received(&mut self, socket: SocketId, message: &[u8], at: Instant) {
        let (Some(path), Some(key)) = (self.path(socket), EventKey::of_message(message)) else {
            return;
        };
        let port = usize::from(path == Path::B);
        let index = self.ports[port].rx_index;
        self.ports[port].rx_index = index.wrapping_add(1);
        if !self.lose_rx_records
            && let Some(record) = self.record(at, path, key, index)
        {
            self.ports[port].rx.record(record);
        }
        if let Some(matched) = self.ports[port].rx.frame(index, &frame(message)) {
            self.timestamps.publish_rx(matched);
        }
    }
}

/// The MAC model of one device, shared by its PTP driver's [`WithMac`].
#[derive(Clone)]
pub struct SharedMac(Arc<Mutex<Mac>>);

impl std::fmt::Debug for SharedMac {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedMac").finish_non_exhaustive()
    }
}

impl SharedMac {
    /// A MAC that timestamps with `fabric` and publishes into
    /// `timestamps`. With `lose_rx_records` every RX record is lost, as a
    /// full queue would lose it.
    pub fn new(
        fabric: SharedBridge,
        timestamps: HardwareTimestamps,
        lose_rx_records: bool,
    ) -> Self {
        let port = |path| Port {
            rx: RxMatcher::new(path),
            tx: TxMatcher::new(path),
            rx_index: 0,
            tx_index: 0,
        };
        Self(Arc::new(Mutex::new(Mac {
            fabric,
            timestamps,
            ports: [port(Path::A), port(Path::B)],
            event_sockets: Vec::new(),
            lose_rx_records,
        })))
    }

    fn lock(&self) -> MutexGuard<'_, Mac> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The PTP driver's net with the MAC model in between.
pub struct MacNet<'a> {
    net: &'a mut dyn Net,
    mac: &'a SharedMac,
}

impl<'a> MacNet<'a> {
    /// `net` with `mac`.
    pub fn new(net: &'a mut dyn Net, mac: &'a SharedMac) -> Self {
        Self { net, mac }
    }
}

impl Net for MacNet<'_> {
    fn interfaces(&self) -> Interfaces {
        self.net.interfaces()
    }
    fn link_up(&self, path: Path) -> bool {
        self.net.link_up(path)
    }
    fn bind(&mut self, spec: &BindSpec) -> Result<SocketId, NetError> {
        let socket = self.net.bind(spec)?;
        if let (EVENT_PORT, BindAt::Path(path)) = (spec.port, spec.at) {
            self.mac.lock().event_sockets.push((socket, path));
        }
        Ok(socket)
    }
    fn bind_with_mapping(
        &mut self,
        spec: &BindSpec,
        clock: &PtpClock,
    ) -> Result<SocketId, NetError> {
        self.net.bind_with_mapping(spec, clock)
    }
    fn local_addr(&self, socket: SocketId) -> Result<SocketAddrV4, NetError> {
        self.net.local_addr(socket)
    }
    fn close(&mut self, socket: SocketId) {
        self.net.close(socket);
    }
    fn send(
        &mut self,
        socket: SocketId,
        to: SocketAddrV4,
        datagram: &[u8],
    ) -> Result<Instant, NetError> {
        let sent = self.net.send(socket, to, datagram)?;
        self.mac.lock().sent(socket, datagram, sent);
        Ok(sent)
    }
    fn recv_until(
        &mut self,
        socket: SocketId,
        buf: &mut [u8],
        until: Instant,
    ) -> Result<Option<Received>, NetError> {
        let received = self.net.recv_until(socket, buf, until)?;
        if let Some(received) = &received {
            self.mac
                .lock()
                .received(socket, &buf[..received.len], received.at);
        }
        Ok(received)
    }
    fn drained_until(&self, socket: SocketId) -> Option<Instant> {
        self.net.drained_until(socket)
    }
    fn reader_stats(&self, socket: SocketId) -> Option<ReaderStats> {
        self.net.reader_stats(socket)
    }
    fn join(&mut self, socket: SocketId, group: Ipv4Addr) -> Result<(), NetError> {
        self.net.join(socket, group)
    }
    fn leave(&mut self, socket: SocketId, group: Ipv4Addr) -> Result<(), NetError> {
        self.net.leave(socket, group)
    }
    fn memberships(
        &mut self,
        socket: SocketId,
        groups: usize,
    ) -> Result<Box<dyn Memberships>, NetError> {
        self.net.memberships(socket, groups)
    }
    fn set_dscp(&mut self, socket: SocketId, dscp: Dscp) -> Result<(), NetError> {
        self.net.set_dscp(socket, dscp)
    }
    fn set_multicast_ttl(&mut self, socket: SocketId, ttl: NonZeroU8) -> Result<(), NetError> {
        self.net.set_multicast_ttl(socket, ttl)
    }
}

/// A PTP driver with the MAC model on its net. Build the driver on a
/// [`MacNet`] of the same model, so that its event sockets are known.
pub struct WithMac<D> {
    driver: D,
    mac: SharedMac,
}

impl<D: Driver> WithMac<D> {
    /// Wraps `driver`.
    pub fn new(driver: D, mac: SharedMac) -> Self {
        Self { driver, mac }
    }
}

impl<D: Driver> Driver for WithMac<D> {
    fn poll(&mut self, now: Instant, net: &mut dyn Net) -> Option<Instant> {
        self.driver.poll(now, &mut MacNet::new(net, &self.mac))
    }

    fn period(&self) -> Option<Period> {
        self.driver.period()
    }
}
