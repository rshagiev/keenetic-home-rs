mod wire;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, Read},
    net::{Ipv4Addr, SocketAddr},
    process::ExitCode,
};
use wire::Client;

type Result<T> = std::result::Result<T, &'static str>;

const CONFIG: &str = "/var/lib/homebridge/config.json";
const STATE_QUERY: [u8; 16] = [
    0x0c, 0, 0xbb, 0, 0x06, 0x80, 0, 0, 2, 0, 0x11, 1, 0x2b, 0x7e, 0, 0,
];
const INFO_QUERY: [u8; 16] = [
    0x0c, 0, 0xbb, 0, 0x06, 0x80, 0, 0, 2, 0, 0x21, 1, 0x1b, 0x7e, 0, 0,
];

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct State {
    power: u8,
    mode: u8,
    temperature: f64,
    fan_speed: u8,
    vertical_fixation: u8,
    horizontal_fixation: u8,
    mute: u8,
    turbo: u8,
    sleep: u8,
    health: u8,
    clean: u8,
    display: u8,
    mildew: u8,
    ambient_temp: f64,
    comfwind: u8,
}

impl State {
    fn from_device(data: &[u8], info: &[u8]) -> Result<Self> {
        if data.len() < 24 || info.len() < 34 || data[2] != 0xbb || info[2] != 0xbb {
            return Err("incomplete air conditioner status");
        }
        let temperature = f64::from((data[12] >> 3) + 8) + f64::from(data[14] >> 7) / 2.0;
        let ambient_whole = (info[17] & 31) + if info[17] > 63 { 32 } else { 0 };
        let ambient_temp = f64::from(ambient_whole) + f64::from(info[33]) / 10.0;
        Ok(Self {
            power: (data[20] >> 5) & 1,
            mode: data[17] >> 5,
            temperature,
            fan_speed: data[15] >> 5,
            vertical_fixation: data[12] & 7,
            horizontal_fixation: data[13] & 7,
            mute: data[16] >> 7,
            turbo: (data[16] >> 6) & 1,
            sleep: (data[17] >> 2) & 1,
            health: (data[20] >> 1) & 1,
            clean: (data[20] >> 2) & 1,
            display: (data[22] >> 4) & 1,
            mildew: (data[22] >> 3) & 1,
            ambient_temp,
            comfwind: 0,
        })
    }

    fn payload(&self) -> [u8; 27] {
        let whole = self.temperature.floor() as u8;
        let half = u8::from(self.temperature.fract() >= 0.5);
        let mut bytes = [0; 27];
        bytes[..12].copy_from_slice(&[25, 0, 0xbb, 0, 6, 0x80, 0, 0, 0x0f, 0, 1, 1]);
        bytes[12] = ((whole - 8) << 3) | self.vertical_fixation;
        bytes[13] = self.horizontal_fixation << 5;
        bytes[14] = (half << 7) | 0x0f;
        bytes[15] = self.fan_speed << 5;
        bytes[16] = (self.mute << 7) | (self.turbo << 6);
        bytes[17] = (self.mode << 5) | (self.sleep << 2);
        bytes[20] = (self.power << 5) | (self.clean << 2) | (self.health << 1);
        bytes[22] = (self.display << 4) | (self.mildew << 3);
        let checksum = payload_checksum(&bytes[2..25]);
        bytes[25..27].copy_from_slice(&checksum.to_be_bytes());
        bytes
    }
}

fn payload_checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = data
        .chunks(2)
        .map(|part| u32::from(u16::from_be_bytes([part[0], *part.get(1).unwrap_or(&0)])))
        .sum();
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Change {
    power: Option<u8>,
    mode: Option<u8>,
    temperature: Option<f64>,
    fan_speed: Option<u8>,
    vertical_fixation: Option<u8>,
    horizontal_fixation: Option<u8>,
    mute: Option<u8>,
    turbo: Option<u8>,
    sleep: Option<u8>,
    health: Option<u8>,
    clean: Option<u8>,
    display: Option<u8>,
    mildew: Option<u8>,
}

impl Change {
    fn validated(self) -> Result<Self> {
        let flags = [
            self.power,
            self.mute,
            self.turbo,
            self.sleep,
            self.health,
            self.clean,
            self.display,
            self.mildew,
        ];
        let ranges = [
            self.fan_speed,
            self.vertical_fixation,
            self.horizontal_fixation,
        ];
        if flags.into_iter().flatten().any(|value| value > 1)
            || ranges.into_iter().flatten().any(|value| value > 7)
            || self
                .mode
                .is_some_and(|mode| !matches!(mode, 0 | 1 | 2 | 4 | 6))
            || self
                .temperature
                .is_some_and(|temp| !(16.0..=32.0).contains(&temp) || (temp * 2.0).fract() != 0.0)
        {
            return Err("invalid air conditioner setting");
        }
        Ok(self)
    }

    fn apply(&self, state: &mut State) {
        state.power = self.power.unwrap_or(state.power);
        state.mode = self.mode.unwrap_or(state.mode);
        state.temperature = self.temperature.unwrap_or(state.temperature);
        state.fan_speed = self.fan_speed.unwrap_or(state.fan_speed);
        state.vertical_fixation = self.vertical_fixation.unwrap_or(state.vertical_fixation);
        state.horizontal_fixation = self
            .horizontal_fixation
            .unwrap_or(state.horizontal_fixation);
        state.mute = self.mute.unwrap_or(state.mute);
        state.turbo = self.turbo.unwrap_or(state.turbo);
        state.sleep = self.sleep.unwrap_or(state.sleep);
        state.health = self.health.unwrap_or(state.health);
        state.clean = self.clean.unwrap_or(state.clean);
        state.display = self.display.unwrap_or(state.display);
        state.mildew = self.mildew.unwrap_or(state.mildew);
    }

    fn verified(&self, state: &State) -> bool {
        let mut expected = state.clone();
        self.apply(&mut expected);
        expected.power == state.power
            && expected.mode == state.mode
            && expected.temperature == state.temperature
            && expected.fan_speed == state.fan_speed
            && expected.vertical_fixation == state.vertical_fixation
            && expected.horizontal_fixation == state.horizontal_fixation
            && expected.mute == state.mute
            && expected.turbo == state.turbo
            && expected.sleep == state.sleep
            && expected.health == state.health
            && expected.clean == state.clean
            && expected.display == state.display
            && expected.mildew == state.mildew
    }
}

fn read_device(client: &mut Client) -> Result<State> {
    let data = client.request(&STATE_QUERY)?;
    let info = client.request(&INFO_QUERY)?;
    State::from_device(&data, &info)
}

fn apply_change(client: &mut Client, change: Change) -> Result<State> {
    let mut state = read_device(client)?;
    if change.verified(&state) {
        return Ok(state);
    }
    change.apply(&mut state);
    let reply = client.request(&state.payload())?;
    if reply.get(2) != Some(&0xbb) {
        return Err("air conditioner did not acknowledge setting");
    }
    let mut current = read_device(client)?;
    if !change.verified(&current) {
        std::thread::sleep(std::time::Duration::from_millis(250));
        current = read_device(client)?;
        if !change.verified(&current) {
            return Err("air conditioner state differs from requested settings");
        }
    }
    Ok(current)
}

fn address(ip: &str, mac: &str) -> Result<(SocketAddr, [u8; 6])> {
    let ip = ip
        .parse::<Ipv4Addr>()
        .ok()
        .filter(Ipv4Addr::is_private)
        .ok_or("invalid air conditioner LAN address")?;
    let mac = mac
        .split(':')
        .map(|octet| {
            if octet.len() != 2 {
                return Err("invalid air conditioner MAC");
            }
            u8::from_str_radix(octet, 16).map_err(|_| "invalid air conditioner MAC")
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((
        (ip, 80).into(),
        mac.try_into().map_err(|_| "invalid air conditioner MAC")?,
    ))
}

fn configured_device() -> Result<(SocketAddr, [u8; 6])> {
    let input = fs::read(CONFIG).map_err(|_| "could not read Homebridge configuration")?;
    let config: Value =
        serde_json::from_slice(&input).map_err(|_| "invalid Homebridge configuration")?;
    let platforms = config["platforms"]
        .as_array()
        .ok_or("missing Homebridge platforms")?;
    let mut devices = platforms
        .iter()
        .filter(|entry| entry["platform"] == "AcFreedom")
        .filter_map(|entry| entry["devices"].as_array())
        .flatten()
        .filter(|device| device["connection"] == "local");
    let device = devices
        .next()
        .ok_or("local air conditioner profile missing")?;
    if devices.next().is_some() {
        return Err("pass the address of the air conditioner explicitly");
    }
    let ip = device["local"]["ip"]
        .as_str()
        .ok_or("missing air conditioner address")?;
    let mac = device["local"]["mac"]
        .as_str()
        .ok_or("missing air conditioner MAC")?;
    address(ip, mac)
}

fn run() -> Result<State> {
    let args: Vec<_> = env::args().skip(1).collect();
    let (action, endpoint) = match args.as_slice() {
        [action] => (action, configured_device()?),
        [action, ip, mac] => (action, address(ip, mac)?),
        _ => return Err("expected status or set with optional address and MAC"),
    };
    let change = match action.as_str() {
        "status" => None,
        "set" => {
            let mut input = Vec::new();
            io::stdin()
                .take(4097)
                .read_to_end(&mut input)
                .map_err(|_| "could not read setting")?;
            if input.len() > 4096 {
                return Err("air conditioner request too large");
            }
            let change: Change = serde_json::from_slice(&input)
                .map_err(|_| "invalid or unsupported air conditioner setting")?;
            Some(change.validated()?)
        }
        _ => return Err("unsupported air conditioner action"),
    };
    let mut client = Client::connect(endpoint.0, endpoint.1)?;
    match change {
        Some(change) => apply_change(&mut client, change),
        None => read_device(&mut client),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(state) => {
            println!("{}", json!({"ok":true,"state":state}));
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("aircon: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::UdpSocket, thread};

    fn sample(display: bool) -> Vec<u8> {
        let mut data = vec![0; 32];
        data[2] = 0xbb;
        data[12] = ((26 - 8) << 3) | 7;
        data[13] = 5;
        data[14] = 128;
        data[17] = 4 << 5;
        data[22] = (u8::from(display) << 4) | 8;
        data
    }

    fn ambient(request: Vec<u8>) -> Vec<u8> {
        assert_eq!(request, INFO_QUERY);
        let mut info = vec![0; 48];
        info[2] = 0xbb;
        info[17] = 27;
        info[33] = 5;
        info
    }

    #[test]
    fn merges_display_update_with_fresh_state_and_checks_readback() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        let mock = thread::spawn(move || {
            let handlers: [fn(Vec<u8>) -> Vec<u8>; 5] = [
                |request| {
                    assert_eq!(request, STATE_QUERY);
                    sample(true)
                },
                ambient,
                |request| {
                    assert_eq!(
                        &request[..12],
                        &[25, 0, 0xbb, 0, 6, 0x80, 0, 0, 0x0f, 0, 1, 1]
                    );
                    assert_eq!(&request[12..18], &[151, 160, 0x8f, 0, 0, 128]);
                    assert_eq!(request[20], 0);
                    assert_eq!(request[22], 8);
                    assert_eq!(
                        &request[25..27],
                        &payload_checksum(&request[2..25]).to_be_bytes()
                    );
                    sample(false)
                },
                |request| {
                    assert_eq!(request, STATE_QUERY);
                    sample(false)
                },
                ambient,
            ];
            wire::fixture::run(&socket, handlers);
        });
        let mut client = Client::connect(addr, [0; 6]).unwrap();
        let status = apply_change(
            &mut client,
            Change {
                display: Some(0),
                ..Change::default()
            },
        )
        .unwrap();
        assert_eq!(status.temperature, 26.5);
        assert_eq!(status.ambient_temp, 27.5);
        assert_eq!(status.display, 0);
        mock.join().unwrap();
    }
}
