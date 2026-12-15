use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

/// What kind of Cast receiver a device is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CastKind {
    /// Audio only: Google Home, Nest Audio, Nest Mini, Cast-enabled speakers.
    Speaker,
    /// Has a screen: Chromecast, Google TV, TVs with Cast built in, Nest Hub.
    Tv,
    /// A speaker group set up in the Google Home app.
    Group,
}

impl CastKind {
    /// From the mDNS TXT records: `md` (model) and `ca` (capability bits, bit 0 = video out).
    pub fn classify(model: &str, capabilities: Option<u32>) -> Self {
        if model.eq_ignore_ascii_case("Google Cast Group") {
            Self::Group
        } else if capabilities.is_some_and(|ca| ca & 1 != 0) {
            Self::Tv
        } else {
            Self::Speaker
        }
    }
}

/// A Google Cast receiver found on the LAN via mDNS (`_googlecast._tcp`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CastDevice {
    /// Stable device id from the TXT `id` record.
    pub id: String,
    /// User-facing name, e.g. "Bedroom speaker".
    pub name: String,
    /// Model, e.g. "Nest Audio", "Google Home", "Google Cast Group".
    pub model: String,
    pub kind: CastKind,
    pub ip: Ipv4Addr,
    pub port: u16,
}

/// Browses for Cast receivers for `timeout`. Blocking; call from a blocking-capable thread.
pub fn discover(timeout: Duration) -> Vec<CastDevice> {
    let Ok(daemon) = mdns_sd::ServiceDaemon::new() else {
        return Vec::new();
    };
    let mut found: Vec<CastDevice> = Vec::new();
    if let Ok(rx) = daemon.browse("_googlecast._tcp.local.") {
        let deadline = Instant::now() + timeout;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(left) {
                Ok(mdns_sd::ServiceEvent::ServiceResolved(svc)) => {
                    let Some(ip) = svc.get_addresses_v4().into_iter().next() else {
                        continue;
                    };
                    let id = svc
                        .get_property_val_str("id")
                        .map(str::to_owned)
                        .unwrap_or_else(|| svc.fullname.clone());
                    let name = svc
                        .get_property_val_str("fn")
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("Cast device")
                        .to_owned();
                    let model = svc.get_property_val_str("md").unwrap_or("").to_owned();
                    let capabilities = svc
                        .get_property_val_str("ca")
                        .and_then(|ca| ca.trim().parse().ok());
                    let kind = CastKind::classify(&model, capabilities);
                    let device = CastDevice {
                        id,
                        name,
                        model,
                        kind,
                        ip,
                        port: svc.port,
                    };
                    match found.iter_mut().find(|d| d.id == device.id) {
                        Some(existing) => *existing = device,
                        None => found.push(device),
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }
    let _ = daemon.shutdown();
    found.sort_by_key(|a| a.name.to_lowercase());
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_by_model_and_video_bit() {
        assert_eq!(CastKind::classify("Nest Audio", Some(2052)), CastKind::Speaker);
        assert_eq!(CastKind::classify("Chromecast", Some(4101)), CastKind::Tv);
        assert_eq!(CastKind::classify("Google Cast Group", Some(4101)), CastKind::Group);
        assert_eq!(CastKind::classify("Google Home", None), CastKind::Speaker);
    }
}
