#[path = "../../support/hap-build/announce.rs"]
mod announce;
mod devices;
mod graph;
mod layout;
#[path = "../../support/hap-build/legacy.rs"]
mod legacy;
mod mapping;

use devices::Devices;
use hap::{
    Config,
    accessory::{AccessoryCategory, HapAccessory},
    server::{IpServer, Server},
};
use layout::{Accessory, Layout};
use legacy::LegacyStorage;
use serde::Deserialize;
use serde_json::json;
use std::{
    env,
    fs::{self, File},
    net::{IpAddr, Ipv4Addr},
    path::Path,
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

fn read(path: &str) -> Result<Layout, Error> {
    Ok(serde_json::from_reader(File::open(path)?)?)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PublishedGraph {
    config_version: u64,
    config_hash: String,
    display_name: String,
    model: Option<String>,
}

fn open(
    layout: Layout,
    state: &Path,
) -> Result<
    (
        PublishedGraph,
        legacy::Identity,
        LegacyStorage,
        Vec<Accessory>,
        hap::MacAddress,
        u16,
    ),
    Error,
> {
    let device_id: hap::MacAddress = layout.username.parse()?;
    let suffix = device_id
        .to_hex_string()
        .to_ascii_uppercase()
        .replace(':', "");
    let identity_path = state.join(format!("AccessoryInfo.{suffix}.json"));
    let graph: PublishedGraph = serde_json::from_reader(File::open(&identity_path)?)?;
    if graph.config_version != layout.configuration || graph.config_hash != layout.graph_sha1 {
        return Err("main bridge configuration changed since the layout was captured".into());
    }
    let port = layout.port;
    let accessories = layout.build()?;
    let ids = accessories.iter().map(HapAccessory::get_id).collect();
    let (identity, store) = LegacyStorage::open(identity_path, ids)?;
    Ok((graph, identity, store, accessories, device_id, port))
}

async fn add(
    server: &IpServer,
    graph: Vec<Accessory>,
    devices: Option<Devices>,
) -> Result<(), Error> {
    for mut accessory in graph {
        if let (Some(devices), Some(role)) = (&devices, accessory.role) {
            let driver = devices.driver(role);
            let fields = accessory.bind(&driver, role).await?;
            let handle = server.add_accessory(accessory).await?;
            layout::refresh(handle, driver, fields);
        } else {
            server.add_accessory(accessory).await?;
        }
    }
    Ok(())
}

async fn fixture(
    layout: Layout,
    identity_path: &str,
    port: u16,
    devices: Option<Devices>,
) -> Result<(), Error> {
    if port < 1024 || port == layout.port {
        return Err("fixture requires a separate unprivileged port".into());
    }
    let config_number = layout.configuration;
    let graph = layout.build()?;
    let ids = graph.iter().map(HapAccessory::get_id).collect();
    let work = tempfile::tempdir()?;
    let identity_copy = work.path().join("AccessoryInfo.fixture.json");
    fs::copy(Path::new(identity_path), &identity_copy)?;
    let (identity, storage) = LegacyStorage::open(identity_copy, ids)?;
    if identity.setup != "PLT1" {
        return Err("fixture requires the synthetic pairing identity".into());
    }
    let config = Config {
        host: IpAddr::V4(Ipv4Addr::LOCALHOST),
        port,
        name: "KN1012 Main Bridge Fixture".into(),
        device_id: "02:00:00:00:91:12".parse()?,
        device_ed25519_keypair: identity.keypair()?,
        configuration_number: config_number,
        category: AccessoryCategory::Bridge,
        protocol_version: "1.1".into(),
        external_mdns: true,
        ..Default::default()
    };
    let server = IpServer::new(config, storage).await?;
    add(&server, graph, devices).await?;
    println!("Main HAP fixture listening on loopback");
    server.run_handle().await?;
    Ok(())
}

async fn serve(layout: Layout, state: &Path, host: Ipv4Addr) -> Result<(), Error> {
    if !host.is_private() {
        return Err("main HAP needs a private LAN address".into());
    }
    let (graph, identity, store, accessories, device_id, port) = open(layout, state)?;
    let config = Config {
        host: IpAddr::V4(host),
        port,
        name: graph.model.unwrap_or_else(|| "homebridge".into()),
        device_id,
        device_ed25519_keypair: identity.keypair()?,
        configuration_number: graph.config_version,
        category: AccessoryCategory::Bridge,
        protocol_version: "1.1".into(),
        external_mdns: true,
        ..Default::default()
    };
    let hostname = format!("{}.local.", graph.display_name.replace(' ', "-"));
    let server = IpServer::new(config, store).await?;
    add(&server, accessories, Some(Devices::system())).await?;
    let configuration = server.config_pointer();
    let config = configuration.lock().await;
    let _advertisement = announce::Announcement::publish_as(
        &config,
        &identity.setup,
        &graph.display_name,
        &hostname,
    )?;
    drop(config);
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    println!("Main Rust HAP configured on {host}:{port}");
    tokio::select! {
        result = server.run_handle() => { result?; },
        _ = terminate.recv() => {},
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Error> {
    let args: Vec<_> = env::args().skip(1).collect();
    match args.as_slice() {
        [command, graph, state] if command == "check" || command == "preflight" => {
            let (_, _, _, mut accessories, _, _) = open(read(graph)?, Path::new(state))?;
            if command == "preflight" {
                let devices = Devices::system();
                for accessory in &mut accessories {
                    if let Some(role) = accessory.role {
                        accessory.bind(&devices.driver(role), role).await?;
                    }
                }
                devices.check().await?;
            }
            println!("Main bridge graph, signing key and existing pairings verified");
            Ok(())
        }
        [command, graph, state, host] if command == "serve" => {
            serve(read(graph)?, Path::new(state), host.parse()?).await
        }
        [command, graph] if command == "describe" => {
            let layout = read(graph)?;
            let username = layout.username.clone();
            let configuration = layout.configuration;
            let data = layout.build()?;
            println!(
                "{}",
                json!({ "username":username, "configuration":configuration, "accessories":data })
            );
            Ok(())
        }
        [command, graph, identity, port] if command == "fixture" => {
            fixture(read(graph)?, identity, port.parse()?, None).await
        }
        [command, graph, identity, port, scripts] if command == "fixture" => {
            fixture(read(graph)?, identity, port.parse()?, Some(Devices::fixture(Path::new(scripts)))).await
        }
        _ => Err(
            "usage: kn1012-home describe LAYOUT | check LAYOUT PERSIST | fixture LAYOUT SYNTHETIC_IDENTITY PORT".into(),
        ),
    }
}
