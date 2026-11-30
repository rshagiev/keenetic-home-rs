use aes::Aes128;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use md5::{Digest, Md5};
use serde_json::{Value, json};
use std::{
    io,
    net::{SocketAddr, UdpSocket},
    time::{Duration, Instant},
};

const MAGIC: [u8; 2] = [0x21, 0x31];
const HEADER_SIZE: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_millis(1_500);
const MAX_PACKET: usize = 8_192;

type Result<T> = std::result::Result<T, &'static str>;

struct Wire {
    token: [u8; 16],
    key: [u8; 16],
    iv: [u8; 16],
}

impl Wire {
    fn new(token: [u8; 16]) -> Self {
        let key = Md5::digest(token).into();
        let mut iv = Md5::new();
        iv.update(key);
        iv.update(token);
        Self {
            token,
            key,
            iv: iv.finalize().into(),
        }
    }

    fn checksum(&self, head: &[u8], encrypted: &[u8]) -> [u8; 16] {
        let mut hash = Md5::new();
        hash.update(head);
        hash.update(self.token);
        hash.update(encrypted);
        hash.finalize().into()
    }

    fn encode(&self, device_id: [u8; 4], timestamp: u32, payload: &Value) -> Result<Vec<u8>> {
        let payload = serde_json::to_vec(payload).map_err(|_| "cannot serialize MIoT command")?;
        let encrypted = cbc::Encryptor::<Aes128>::new(&self.key.into(), &self.iv.into())
            .encrypt_padded_vec_mut::<Pkcs7>(&payload);
        let length =
            u16::try_from(HEADER_SIZE + encrypted.len()).map_err(|_| "MIoT command too long")?;
        let mut packet = Vec::with_capacity(usize::from(length));
        packet.extend_from_slice(&MAGIC);
        packet.extend_from_slice(&length.to_be_bytes());
        packet.extend_from_slice(&[0; 4]);
        packet.extend_from_slice(&device_id);
        packet.extend_from_slice(&timestamp.to_be_bytes());
        packet.extend_from_slice(&self.checksum(&packet, &encrypted));
        packet.extend_from_slice(&encrypted);
        Ok(packet)
    }

    fn decode(&self, packet: &[u8], device_id: [u8; 4]) -> Result<Value> {
        packet_header(packet)?;
        if packet.len() <= HEADER_SIZE || packet[8..12] != device_id {
            return Err("unexpected MIoT device response");
        }
        let checksum = self.checksum(&packet[..16], &packet[HEADER_SIZE..]);
        let difference = checksum
            .iter()
            .zip(&packet[16..32])
            .fold(0_u8, |difference, (a, b)| difference | (a ^ b));
        if difference != 0 {
            return Err("MIoT response has an invalid checksum");
        }
        let mut plaintext = cbc::Decryptor::<Aes128>::new(&self.key.into(), &self.iv.into())
            .decrypt_padded_vec_mut::<Pkcs7>(&packet[HEADER_SIZE..])
            .map_err(|_| "cannot decode MIoT response")?;
        while plaintext.last() == Some(&0) {
            plaintext.pop();
        }
        serde_json::from_slice(&plaintext).map_err(|_| "invalid MIoT response")
    }
}

fn packet_header(packet: &[u8]) -> Result<()> {
    if packet.len() < HEADER_SIZE
        || packet[..2] != MAGIC
        || usize::from(u16::from_be_bytes([packet[2], packet[3]])) != packet.len()
    {
        return Err("invalid miIO packet header");
    }
    Ok(())
}

pub struct Client {
    socket: UdpSocket,
    wire: Wire,
    device_id: [u8; 4],
    stamp: u32,
    started: Instant,
    next_id: u32,
}

impl Client {
    pub fn connect(address: SocketAddr, token: [u8; 16]) -> Result<Self> {
        let socket = UdpSocket::bind("0.0.0.0:0").map_err(network_error)?;
        socket.connect(address).map_err(network_error)?;
        socket
            .set_read_timeout(Some(IO_TIMEOUT))
            .map_err(network_error)?;
        socket
            .set_write_timeout(Some(IO_TIMEOUT))
            .map_err(network_error)?;
        let mut hello = [0xff; HEADER_SIZE];
        hello[..4].copy_from_slice(&[0x21, 0x31, 0, 32]);
        socket.send(&hello).map_err(network_error)?;
        let mut reply = [0; MAX_PACKET];
        let length = socket.recv(&mut reply).map_err(network_error)?;
        packet_header(&reply[..length])?;
        if length != HEADER_SIZE {
            return Err("unexpected miIO handshake response");
        }
        let device_id = reply[8..12]
            .try_into()
            .map_err(|_| "missing device identifier")?;
        let stamp = u32::from_be_bytes(
            reply[12..16]
                .try_into()
                .map_err(|_| "missing device timestamp")?,
        );
        let mut random = [0; 4];
        getrandom::fill(&mut random).map_err(|_| "cannot select MIoT message identifier")?;
        let next_id = 1 + (u32::from_ne_bytes(random) % 1_000_000);
        Ok(Self {
            socket,
            wire: Wire::new(token),
            device_id,
            stamp,
            started: Instant::now(),
            next_id,
        })
    }

    pub fn command(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let timestamp = self
            .stamp
            .saturating_add(self.started.elapsed().as_secs() as u32);
        let packet = self.wire.encode(
            self.device_id,
            timestamp,
            &json!({
                "id":id, "method":method, "params":params
            }),
        )?;
        self.socket.send(&packet).map_err(network_error)?;
        let mut packet = [0; MAX_PACKET];
        let length = self.socket.recv(&mut packet).map_err(network_error)?;
        let response = self.wire.decode(&packet[..length], self.device_id)?;
        if response["id"].as_u64() != Some(u64::from(id)) {
            return Err("MIoT response belongs to another command");
        }
        if !response["error"].is_null() {
            return Err("device rejected MIoT command");
        }
        response
            .get("result")
            .cloned()
            .ok_or("device omitted MIoT result")
    }
}

fn network_error(error: io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => "MIoT response timed out",
        _ => "MIoT transport failed",
    }
}

#[cfg(test)]
pub mod fixtures {
    use super::*;

    pub const TOKEN: [u8; 16] = [0x5a; 16];
    const ID: [u8; 4] = [0, 9, 8, 7];

    pub fn handshake(socket: &UdpSocket) -> SocketAddr {
        let mut bytes = [0; 8192];
        let (length, peer) = socket.recv_from(&mut bytes).unwrap();
        assert_eq!(length, 32);
        assert_eq!(&bytes[..4], &[0x21, 0x31, 0, 32]);
        bytes[8..12].copy_from_slice(&ID);
        bytes[12..16].copy_from_slice(&1_700_000_000_u32.to_be_bytes());
        socket.send_to(&bytes[..32], peer).unwrap();
        peer
    }

    pub fn exchange(socket: &UdpSocket, peer: SocketAddr, response: impl FnOnce(Value) -> Value) {
        let mut bytes = [0; 8192];
        let (length, source) = socket.recv_from(&mut bytes).unwrap();
        assert_eq!(source, peer);
        let wire = Wire::new(TOKEN);
        let request = wire.decode(&bytes[..length], ID).unwrap();
        let id = request["id"].clone();
        let result = response(request);
        let reply = wire
            .encode(ID, 1_700_000_000, &json!({"id":id, "result":result}))
            .unwrap();
        socket.send_to(&reply, peer).unwrap();
    }

    #[test]
    fn validates_device_id_and_token_for_ciphertext() {
        let wire = Wire::new(TOKEN);
        let reply = wire
            .encode(
                ID,
                42,
                &json!({"id":1,"result":{"model":"xiaomi.airp.mp4"}}),
            )
            .unwrap();
        assert!(Wire::new([0; 16]).decode(&reply, ID).is_err());
        assert!(wire.decode(&reply, [0; 4]).is_err());
        assert_eq!(
            wire.decode(&reply, ID).unwrap()["result"]["model"],
            "xiaomi.airp.mp4"
        );
    }
}
