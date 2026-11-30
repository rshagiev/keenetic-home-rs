mod companion;
mod opack;

use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent};
use serde::Deserialize;
use std::{
    fs,
    io::{self, Read},
    net::Ipv4Addr,
    os::unix::fs::PermissionsExt,
    process::ExitCode,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, &'static str>;

const PROFILE: &str = "/var/lib/homebridge/exit-companion.json";

#[derive(Deserialize)]
struct Profile {
    address: Ipv4Addr,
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

fn discover(address: Ipv4Addr) -> Result<u16> {
    let daemon = ServiceDaemon::new().map_err(|_| "could not start Apple TV mDNS discovery")?;
    daemon
        .disable_interface(IfKind::IPv6)
        .map_err(|_| "could not select Apple TV IPv4 discovery")?;
    let events = daemon
        .browse("_companion-link._tcp.local.")
        .map_err(|_| "could not browse for Apple TV Companion")?;
    let deadline = Instant::now() + Duration::from_secs(4);
    let result = loop {
        let time = deadline.saturating_duration_since(Instant::now());
        if time.is_zero() {
            break Err("paired Apple TV did not advertise Companion");
        }
        match events.recv_timeout(time) {
            Ok(ServiceEvent::ServiceResolved(service))
                if service.get_addresses_v4().contains(&address) && service.port != 0 =>
            {
                break Ok(service.port);
            }
            Ok(_) => {}
            Err(_) => break Err("paired Apple TV did not advertise Companion"),
        }
    };
    let _ = daemon.shutdown();
    result
}

fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let action = args.next().ok_or("expected Apple TV check or sleep")?;
    if !matches!(action.as_str(), "check" | "sleep") {
        return Err("expected Apple TV check or sleep");
    }
    let profile = load(args.next().as_deref())?;
    if !profile.address.is_private() || args.next().is_some() {
        return Err("expected paired Apple TV on the LAN");
    }
    let pairing = companion::Credentials::parse(&profile.credentials)?;
    let endpoint = (profile.address, discover(profile.address)?).into();
    let mut device = companion::Client::connect(endpoint, &pairing)?;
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
