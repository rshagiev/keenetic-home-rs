mod miio;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    fs,
    net::{Ipv4Addr, SocketAddr},
    process::ExitCode,
};

const PROFILE: &str = "/var/lib/homebridge/local-devices.json";
const MODEL: &str = "xiaomi.airp.mp4";
const PORT: u16 = 54321;
const PROPERTIES: [Property; 9] = [
    Property("power", 2, 1),
    Property("mode", 2, 4),
    Property("fan_level", 2, 5),
    Property("favorite_level", 14, 1),
    Property("air_quality", 3, 3),
    Property("pm25", 3, 4),
    Property("temperature", 3, 2),
    Property("humidity", 3, 1),
    Property("filter", 4, 1),
];

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Deserialize)]
struct Profile {
    purifier: Purifier,
}

#[derive(Deserialize)]
struct Purifier {
    ip: Ipv4Addr,
    token: String,
}

struct Property(&'static str, u8, u8);

impl Property {
    fn request(&self) -> Value {
        json!({"did":self.0, "siid":self.1, "piid":self.2})
    }
}

fn updates(action: &str) -> Result<Vec<(&'static str, Value)>> {
    Ok(match action {
        "status" => vec![],
        "on" => vec![("power", json!(true))],
        "off" => vec![("power", json!(false))],
        "auto" => vec![("mode", json!(0))],
        "manual" => vec![("mode", json!(5))],
        action => {
            let speed = action
                .strip_prefix("speed-")
                .and_then(|level| level.parse::<u8>().ok())
                .filter(|level| *level <= 11)
                .ok_or("invalid purifier action")?;
            vec![
                ("power", json!(true)),
                ("mode", json!(5)),
                ("favorite_level", json!(speed)),
            ]
        }
    })
}

fn read_status(client: &mut miio::Client) -> Result<Map<String, Value>> {
    let mut status = Map::new();
    for properties in PROPERTIES.chunks(5) {
        let requests = properties.iter().map(Property::request).collect();
        let response = client.command("get_properties", Value::Array(requests))?;
        let rows = response.as_array().ok_or("invalid property response")?;
        for row in rows {
            let name = row["did"]
                .as_str()
                .ok_or("property omitted its identifier")?;
            let value = row.get("value").ok_or("property omitted its value")?;
            if row["code"].as_i64() != Some(0)
                || !properties.iter().any(|property| property.0 == name)
                || status.insert(name.into(), value.clone()).is_some()
            {
                return Err("unexpected property response");
            }
        }
    }
    if status.len() != PROPERTIES.len() {
        return Err("incomplete property response");
    }
    Ok(status)
}

fn execute(client: &mut miio::Client, updates: &[(&str, Value)]) -> Result<Map<String, Value>> {
    if client.command("miIO.info", json!([]))?["model"] != MODEL {
        return Err("unexpected purifier model");
    }
    if !updates.is_empty() {
        let requests = updates
            .iter()
            .map(|(name, value)| {
                let property = PROPERTIES
                    .iter()
                    .find(|property| property.0 == *name)
                    .ok_or("unknown writable property")?;
                let mut request = property.request();
                request["value"] = value.clone();
                Ok(request)
            })
            .collect::<Result<_>>()?;
        let response = client.command("set_properties", Value::Array(requests))?;
        let rows = response.as_array().ok_or("invalid write acknowledgement")?;
        if rows.len() != updates.len() || rows.iter().any(|row| row["code"].as_i64() != Some(0)) {
            return Err("device rejected property update");
        }
    }
    let status = read_status(client)?;
    if updates
        .iter()
        .any(|(name, value)| status.get(*name) != Some(value))
    {
        return Err("purifier readback differs from requested update");
    }
    Ok(status)
}

fn run() -> Result<Map<String, Value>> {
    let mut args = std::env::args().skip(1);
    let action = args.next().ok_or("usage: kn1012-purifier ACTION [PROFILE]")?;
    let profile_path = args.next().unwrap_or_else(|| PROFILE.to_owned());
    if args.next().is_some() {
        return Err("unexpected purifier argument");
    }
    let updates = updates(&action)?;
    let bytes = fs::read(profile_path).map_err(|_| "cannot read local device profile")?;
    let profile: Profile =
        serde_json::from_slice(&bytes).map_err(|_| "invalid local device profile")?;
    let mut token = [0; 16];
    hex::decode_to_slice(profile.purifier.token, &mut token)
        .map_err(|_| "invalid purifier token")?;
    execute(
        &mut miio::Client::connect(SocketAddr::from((profile.purifier.ip, PORT)), token)?,
        &updates,
    )
}

fn main() -> ExitCode {
    match run() {
        Ok(status) => {
            println!("{}", json!({"ok":true, "status":status}));
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("purifier: {error}");
            println!("{}", json!({"ok":false, "error_type":"MiotError"}));
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use miio::fixtures::{TOKEN, exchange, handshake};
    use std::{net::UdpSocket, thread, time::Duration};

    #[test]
    fn sends_one_speed_update_and_reads_all_properties() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let address = socket.local_addr().unwrap();
        let fixture = thread::spawn(move || {
            let peer = handshake(&socket);
            exchange(&socket, peer, |request| {
                assert_eq!(request["method"], "miIO.info");
                json!({"model": MODEL})
            });
            exchange(&socket, peer, |request| {
                assert_eq!(request["method"], "set_properties");
                assert_eq!(
                    request["params"],
                    json!([
                        {"did":"power","siid":2,"piid":1,"value":true},
                        {"did":"mode","siid":2,"piid":4,"value":5},
                        {"did":"favorite_level","siid":14,"piid":1,"value":11}
                    ])
                );
                json!([{"code":0},{"code":0},{"code":0}])
            });
            for count in [5, 4] {
                exchange(&socket, peer, |request| {
                    assert_eq!(request["method"], "get_properties");
                    let properties = request["params"].as_array().unwrap();
                    assert_eq!(properties.len(), count);
                    Value::Array(
                        properties
                            .iter()
                            .map(|property| {
                                let name = property["did"].as_str().unwrap();
                                let value = match name {
                                    "power" => json!(true),
                                    "mode" => json!(5),
                                    "favorite_level" => json!(11),
                                    _ => json!(50),
                                };
                                json!({"did":name, "code":0, "value":value})
                            })
                            .collect(),
                    )
                });
            }
        });
        let mut client = miio::Client::connect(address, TOKEN).unwrap();
        let status = execute(&mut client, &updates("speed-11").unwrap()).unwrap();
        assert_eq!(status.len(), 9);
        assert_eq!(status["favorite_level"], 11);
        assert!(updates("speed-12").is_err());
        fixture.join().unwrap();
    }
}
