mod companion;
mod opack;

use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    net::{Ipv4Addr, SocketAddrV4},
    os::unix::fs::PermissionsExt,
    process::ExitCode,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, &'static str>;

const PROFILE: &str = "/var/lib/homebridge/exit-companion.json";

#[derive(Deserialize)]
struct Profile {
    address: Option<Ipv4Addr>,
    credentials: String,
}

fn load(path: Option<&str>) -> Result<Profile> {
    match path {
        Some("--stdin") => {
            serde_json::from_reader(io::stdin().take(8192)).map_err(|_| "invalid Apple TV profile")
        }
        None | Some("--pending") => {
            let path = if path.is_some() {
                "/var/lib/homebridge/exit-companion.json.pending"
            } else {
                PROFILE
            };
            let file =
                fs::File::open(path).map_err(|_| "Apple TV Companion profile unavailable")?;
            let mode = file
                .metadata()
                .map_err(|_| "Apple TV profile metadata unavailable")?
                .permissions()
                .mode();
            if mode & 0o077 != 0 {
                return Err("Apple TV Companion profile permissions are too broad");
            }
            serde_json::from_reader(file.take(8192)).map_err(|_| "invalid Apple TV profile")
        }
        Some(_) => Err("unsupported Apple TV argument"),
    }
}

fn discover(hint: Option<Ipv4Addr>) -> Result<Vec<SocketAddrV4>> {
    let daemon = ServiceDaemon::new().map_err(|_| "could not start Apple TV mDNS discovery")?;
    daemon
        .disable_interface(IfKind::IPv6)
        .map_err(|_| "could not select Apple TV IPv4 discovery")?;
    let events = daemon
        .browse("_companion-link._tcp.local.")
        .map_err(|_| "could not browse for Apple TV Companion")?;
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut peers = BTreeMap::new();
    loop {
        let time = deadline.saturating_duration_since(Instant::now());
        if time.is_zero() {
            break;
        }
        match events.recv_timeout(time) {
            Ok(ServiceEvent::ServiceResolved(service)) if service.port != 0 => {
                let apple_tv = service
                    .get_property_val_str("rpMd")
                    .is_some_and(|model| model.starts_with("AppleTV"));
                for address in service
                    .get_addresses_v4()
                    .iter()
                    .filter(|ip| ip.is_private())
                {
                    let endpoint = SocketAddrV4::new(*address, service.port);
                    peers
                        .entry(endpoint)
                        .and_modify(|seen| *seen |= apple_tv)
                        .or_insert(apple_tv);
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = daemon.shutdown();
    let mut peers: Vec<_> = peers.into_iter().collect();
    peers.sort_by_key(|(peer, apple_tv)| (Some(*peer.ip()) != hint, !apple_tv));
    let endpoints: Vec<_> = peers
        .into_iter()
        .take(6)
        .map(|(endpoint, _)| endpoint)
        .collect();
    if endpoints.is_empty() {
        return Err("no private Apple TV Companion endpoints advertised");
    }
    Ok(endpoints)
}

fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let action = args.next().ok_or("expected Apple TV check or sleep")?;
    if !matches!(action.as_str(), "check" | "sleep") {
        return Err("expected Apple TV check or sleep");
    }
    let profile = load(args.next().as_deref())?;
    if profile.address.is_some_and(|ip| !ip.is_private()) || args.next().is_some() {
        return Err("expected paired Apple TV on the LAN");
    }
    let pairing = companion::Credentials::parse(&profile.credentials)?;
    let endpoints = discover(profile.address)?;
    let mut device = endpoints
        .into_iter()
        .find_map(|endpoint| companion::Client::connect(endpoint.into(), &pairing).ok())
        .ok_or("no advertised Companion endpoint verified against the existing pairing")?;
    device.identify(&pairing)?;
    if action == "sleep" {
        device.sleep()?;
        println!("Apple TV sleep acknowledged");
    } else {
        println!("Apple TV Companion pairing and encrypted command verified");
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("apple tv: {error}");
            ExitCode::FAILURE
        }
    }
}
