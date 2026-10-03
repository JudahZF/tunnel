//! mDNS and DNS-SD (06 section 1).
//!
//! Only the control plane uses discovery: a device advertises itself
//! ([DISC-01] to [DISC-04]); a client browses for the master ([DISC-05]).
//! Production uses [`MdnsDiscovery`] (mdns-sd); the simulation uses one
//! [`SimDiscoveryHub`] that every simulated device and client joins.

use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent, ServiceInfo};
use tunnel_control::{TxtError, TxtRecord};
use tunnel_types::constants::MDNS_SERVICE;

/// One `_tunnel._udp` service instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceInstance {
    /// The instance name: the device name ([DISC-02]).
    pub name: String,
    /// The path A address.
    pub address: Ipv4Addr,
    /// The control port ([DISC-01]).
    pub port: u16,
    /// The TXT record ([DISC-03]).
    pub txt: TxtRecord,
}

/// A browse result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiscoveryEvent {
    /// An instance appeared or changed.
    Found(ServiceInstance),
    /// An instance went away.
    Lost {
        /// The instance name.
        name: String,
    },
}

/// A discovery error.
#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    /// The mDNS responder fails.
    #[error("mDNS: {0}")]
    Mdns(String),
    /// A TXT record is not valid ([DISC-03]).
    #[error(transparent)]
    Txt(#[from] TxtError),
}

impl From<mdns_sd::Error> for DiscoveryError {
    fn from(error: mdns_sd::Error) -> Self {
        Self::Mdns(error.to_string())
    }
}

/// Service advertising and browsing. No method blocks. Events do not wake
/// the driver: a driver that browses polls [`Discovery::poll_event`] on a
/// timer while it waits.
pub trait Discovery: Send {
    /// Advertises this device, or updates its TXT record within 1 s
    /// ([DISC-04]).
    ///
    /// # Errors
    ///
    /// [`DiscoveryError`].
    fn advertise(&mut self, service: &ServiceInstance) -> Result<(), DiscoveryError>;

    /// Stops advertising.
    ///
    /// # Errors
    ///
    /// [`DiscoveryError`].
    fn withdraw(&mut self) -> Result<(), DiscoveryError>;

    /// Starts browsing for `_tunnel._udp`.
    ///
    /// # Errors
    ///
    /// [`DiscoveryError`].
    fn browse(&mut self) -> Result<(), DiscoveryError>;

    /// The next browse result, or `None`.
    fn poll_event(&mut self) -> Option<DiscoveryEvent>;
}

/// The DNS-SD service type with the `.local.` domain.
fn service_type() -> String {
    format!("{MDNS_SERVICE}.local.")
}

/// mDNS with mdns-sd on the path A interface.
///
/// The responder runs on its own thread (mdns-sd). It probes the instance
/// name and renames it on a conflict ([DISC-02], RFC 6762 section 9). A new
/// TXT record replaces the old one at once ([DISC-04]).
pub struct MdnsDiscovery {
    daemon: ServiceDaemon,
    /// The full name of the advertised instance.
    advertised: Option<String>,
    browse: Option<mdns_sd::Receiver<ServiceEvent>>,
    /// The instance name of each resolved full name, for `Lost`.
    found: BTreeMap<String, String>,
}

impl std::fmt::Debug for MdnsDiscovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MdnsDiscovery")
            .field("advertised", &self.advertised)
            .field("browsing", &self.browse.is_some())
            .finish_non_exhaustive()
    }
}

impl MdnsDiscovery {
    /// A responder on the interface with address `interface`.
    ///
    /// # Errors
    ///
    /// [`DiscoveryError::Mdns`] when the responder cannot start.
    pub fn new(interface: Ipv4Addr) -> Result<Self, DiscoveryError> {
        let daemon = ServiceDaemon::new()?;
        daemon.disable_interface(IfKind::All)?;
        daemon.enable_interface(IfKind::Addr(IpAddr::V4(interface)))?;
        Ok(Self {
            daemon,
            advertised: None,
            browse: None,
            found: BTreeMap::new(),
        })
    }
}

/// Reads a resolved instance. Instances whose TXT record does not decode
/// are not Tunnel devices of this version: they are skipped.
fn instance(service: &mdns_sd::ResolvedService) -> Option<ServiceInstance> {
    let entries = service
        .get_properties()
        .iter()
        .map(|p| (p.key().as_bytes(), p.val().unwrap_or_default()));
    let txt = TxtRecord::from_entries(entries).ok()?;
    // A host can announce several addresses: take the lowest, so the choice
    // repeats.
    let address = service.get_addresses_v4().into_iter().min()?;
    Some(ServiceInstance {
        name: instance_name(service.get_fullname()),
        address,
        port: service.get_port(),
        txt,
    })
}

/// The instance label of a full DNS-SD name: the part before the service
/// type.
fn instance_name(fullname: &str) -> String {
    let suffix = format!(".{}", service_type());
    fullname
        .strip_suffix(&suffix)
        .unwrap_or(fullname)
        .to_owned()
}

impl Discovery for MdnsDiscovery {
    fn advertise(&mut self, service: &ServiceInstance) -> Result<(), DiscoveryError> {
        let entries = service.txt.entries();
        // TxtRecord::to_rdata checks the 255-byte rule of each entry.
        service.txt.to_rdata()?;
        let host = format!("{:x}.local.", service.txt.device);
        let info = ServiceInfo::new(
            &service_type(),
            &service.name,
            &host,
            IpAddr::V4(service.address),
            service.port,
            entries.as_slice(),
        )?;
        let fullname = info.get_fullname().to_owned();
        if let Some(old) = self.advertised.take()
            && old != fullname
        {
            self.daemon.unregister(&old)?;
        }
        // Registering the same full name again replaces its records and
        // announces the new TXT record.
        self.daemon.register(info)?;
        self.advertised = Some(fullname);
        Ok(())
    }

    fn withdraw(&mut self) -> Result<(), DiscoveryError> {
        if let Some(fullname) = self.advertised.take() {
            self.daemon.unregister(&fullname)?;
        }
        Ok(())
    }

    fn browse(&mut self) -> Result<(), DiscoveryError> {
        if self.browse.is_none() {
            self.browse = Some(self.daemon.browse(&service_type())?);
        }
        Ok(())
    }

    fn poll_event(&mut self) -> Option<DiscoveryEvent> {
        loop {
            let event = self.browse.as_ref()?.try_recv().ok()?;
            match event {
                ServiceEvent::ServiceResolved(service) => {
                    if let Some(instance) = instance(&service) {
                        self.found
                            .insert(service.get_fullname().to_owned(), instance.name.clone());
                        return Some(DiscoveryEvent::Found(instance));
                    }
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    if let Some(name) = self.found.remove(&fullname) {
                        return Some(DiscoveryEvent::Lost { name });
                    }
                }
                _ => {}
            }
        }
    }
}

impl Drop for MdnsDiscovery {
    /// Says goodbye for the advertised instance and stops the responder.
    fn drop(&mut self) {
        // Errors only mean that the responder has gone already.
        let _ = self.withdraw();
        let _ = self.daemon.shutdown();
    }
}

/// The registry of a [`SimDiscoveryHub`].
#[derive(Debug, Default)]
struct Registry {
    /// Advertised instances by member.
    services: BTreeMap<u64, ServiceInstance>,
    /// The event queue of each browsing member.
    browsers: BTreeMap<u64, VecDeque<DiscoveryEvent>>,
    next_member: u64,
}

impl Registry {
    fn notify(&mut self, event: &DiscoveryEvent) {
        for queue in self.browsers.values_mut() {
            queue.push_back(event.clone());
        }
    }
}

/// The simulation's shared service registry. Clones share it.
///
/// It has no mDNS timing: an advertisement reaches every browser at once,
/// and a member that drops (a simulated power-off) withdraws its instance,
/// like an mDNS goodbye.
#[derive(Clone, Debug, Default)]
pub struct SimDiscoveryHub {
    registry: Arc<Mutex<Registry>>,
}

impl SimDiscoveryHub {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// A member: one simulated device or client.
    pub fn join(&self) -> SimDiscovery {
        let mut registry = lock(&self.registry);
        let member = registry.next_member;
        registry.next_member += 1;
        SimDiscovery {
            hub: self.clone(),
            member,
        }
    }
}

fn lock(registry: &Mutex<Registry>) -> MutexGuard<'_, Registry> {
    registry.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One member of a [`SimDiscoveryHub`]. Changes reach every browser at
/// once.
#[derive(Debug)]
pub struct SimDiscovery {
    hub: SimDiscoveryHub,
    member: u64,
}

impl Discovery for SimDiscovery {
    fn advertise(&mut self, service: &ServiceInstance) -> Result<(), DiscoveryError> {
        service.txt.to_rdata()?;
        let mut registry = lock(&self.hub.registry);
        if registry.services.get(&self.member) != Some(service) {
            registry.services.insert(self.member, service.clone());
            registry.notify(&DiscoveryEvent::Found(service.clone()));
        }
        Ok(())
    }

    fn withdraw(&mut self) -> Result<(), DiscoveryError> {
        let mut registry = lock(&self.hub.registry);
        if let Some(service) = registry.services.remove(&self.member) {
            registry.notify(&DiscoveryEvent::Lost { name: service.name });
        }
        Ok(())
    }

    fn browse(&mut self) -> Result<(), DiscoveryError> {
        let mut registry = lock(&self.hub.registry);
        if !registry.browsers.contains_key(&self.member) {
            let known = registry
                .services
                .values()
                .cloned()
                .map(DiscoveryEvent::Found)
                .collect();
            registry.browsers.insert(self.member, known);
        }
        Ok(())
    }

    fn poll_event(&mut self) -> Option<DiscoveryEvent> {
        lock(&self.hub.registry)
            .browsers
            .get_mut(&self.member)?
            .pop_front()
    }
}

impl Drop for SimDiscovery {
    fn drop(&mut self) {
        // Withdraw never fails in the simulation.
        let _ = self.withdraw();
        lock(&self.hub.registry).browsers.remove(&self.member);
    }
}

#[cfg(test)]
mod tests {
    use tunnel_control::TxtAdoption;
    use tunnel_types::{DeviceId, LatencyClass, SystemId};

    use super::*;

    fn instance(name: &str, master: bool) -> ServiceInstance {
        ServiceInstance {
            name: name.into(),
            address: Ipv4Addr::new(10, 0, 0, 1),
            port: 5141,
            txt: TxtRecord {
                device: DeviceId([2, 0, 0, 0, 0, 0, 0, 1]),
                adoption: TxtAdoption::Adopted {
                    system: SystemId([7; 16]),
                    master,
                },
                class: LatencyClass::Host,
                master_capable: true,
                model: "tunnel-host".into(),
            },
        }
    }

    /// [DISC-04] in the simulation: a browser sees the instances that were
    /// there before it browsed, each TXT change, and the goodbye of a
    /// member that goes away.
    #[test]
    fn sim_browse_sees_changes_and_goodbyes() {
        let hub = SimDiscoveryHub::new();
        let mut device = hub.join();
        let mut client = hub.join();
        device.advertise(&instance("a", false)).unwrap();
        client.browse().unwrap();
        assert_eq!(
            client.poll_event(),
            Some(DiscoveryEvent::Found(instance("a", false)))
        );
        device.advertise(&instance("a", false)).unwrap();
        assert_eq!(client.poll_event(), None);
        device.advertise(&instance("a", true)).unwrap();
        assert_eq!(
            client.poll_event(),
            Some(DiscoveryEvent::Found(instance("a", true)))
        );
        drop(device);
        assert_eq!(
            client.poll_event(),
            Some(DiscoveryEvent::Lost { name: "a".into() })
        );
    }
}
