// Wire reference: homebridge-ac-freedom 2.3.9, src/broadlink-api.js.
use aes::Aes128;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit, block_padding::NoPadding};
use std::{
    net::{SocketAddr, UdpSocket},
    time::Duration,
};

use crate::Result;

const AES_IV: [u8; 16] = [
    0x56, 0x2e, 0x17, 0x99, 0x6d, 0x09, 0x3d, 0x28, 0xdd, 0xb3, 0xba, 0x69, 0x5a, 0x2e, 0x6f, 0x58,
];
const AUTH_KEY: [u8; 16] = [
    0x09, 0x76, 0x28, 0x34, 0x3f, 0xe9, 0x9e, 0x23, 0x76, 0x5c, 0x15, 0x13, 0xac, 0xcf, 0x8b, 0x02,
];
const MAGIC: [u8; 8] = [0x5a, 0xa5, 0xaa, 0x55, 0x5a, 0xa5, 0xaa, 0x55];
const HEADER: usize = 0x38;
const TIMEOUT: Duration = Duration::from_millis(1_500);
const AUTH: u8 = 0x65;
const REQUEST: u8 = 0x6a;

fn checksum(data: &[u8]) -> u16 {
    data.iter()
        .fold(0xbeaf_u16, |sum, byte| sum.wrapping_add(u16::from(*byte)))
}

struct Session {
    mac: [u8; 6],
    id: [u8; 4],
    key: [u8; 16],
    sequence: u16,
}

impl Session {
    fn new(mac: [u8; 6]) -> Self {
        Self {
            mac,
            id: [0; 4],
            key: AUTH_KEY,
            sequence: 0,
        }
    }

    fn encode(&self, opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0; HEADER];
        packet[..8].copy_from_slice(&MAGIC);
        packet[0x24..0x26].copy_from_slice(&[0x2a, 0x27]);
        packet[0x26] = opcode;
        packet[0x28..0x2a].copy_from_slice(&self.sequence.to_le_bytes());
        packet[0x2a..0x30].copy_from_slice(&self.mac);
        packet[0x30..0x34].copy_from_slice(&self.id);
        packet[0x34..0x36].copy_from_slice(&checksum(payload).to_le_bytes());

        let mut padded = payload.to_vec();
        padded.resize(padded.len().next_multiple_of(16), 0);
        let cipher = cbc::Encryptor::<Aes128>::new(&self.key.into(), &AES_IV.into());
        packet.extend(cipher.encrypt_padded_vec_mut::<NoPadding>(&padded));

        let sum = checksum(&packet);
        packet[0x20..0x22].copy_from_slice(&sum.to_le_bytes());
        packet
    }

    fn decode(&self, response: &mut [u8], opcode: u8) -> Result<Vec<u8>> {
        if response.len() <= HEADER || response[..8] != MAGIC {
            return Err("invalid Broadlink packet");
        }
        let expected = u16::from_le_bytes([response[0x20], response[0x21]]);
        response[0x20..0x22].fill(0);
        if checksum(response) != expected {
            return Err("invalid Broadlink packet checksum");
        }
        let sequence = u16::from_le_bytes([response[0x28], response[0x29]]);
        if sequence != self.sequence || response[0x26] != opcode {
            return Err("unexpected Broadlink response");
        }
        if response[0x22..0x24] != [0, 0] {
            return Err("Broadlink rejected request");
        }
        let expected = u16::from_le_bytes([response[0x34], response[0x35]]);
        let cipher = cbc::Decryptor::<Aes128>::new(&self.key.into(), &AES_IV.into());
        let payload = cipher
            .decrypt_padded_vec_mut::<NoPadding>(&response[HEADER..])
            .map_err(|_| "invalid Broadlink ciphertext")?;
        if checksum(&payload) != expected {
            return Err("invalid Broadlink payload checksum");
        }
        Ok(payload)
    }
}

pub struct Client {
    socket: UdpSocket,
    session: Session,
}

impl Client {
    pub fn connect(address: SocketAddr, mac: [u8; 6]) -> Result<Self> {
        let socket = UdpSocket::bind("0.0.0.0:0").map_err(|_| "could not open Broadlink socket")?;
        socket
            .connect(address)
            .map_err(|_| "could not reach Broadlink device")?;
        socket
            .set_read_timeout(Some(TIMEOUT))
            .map_err(|_| "could not set Broadlink timeout")?;
        socket
            .set_write_timeout(Some(TIMEOUT))
            .map_err(|_| "could not set Broadlink timeout")?;
        let mut client = Self {
            socket,
            session: Session::new(mac),
        };
        let mut auth = [0; 0x50];
        auth[0x04..0x13].fill(b'1');
        auth[0x1e] = 1;
        auth[0x2d] = 1;
        auth[0x30..0x37].copy_from_slice(b"Test  1");
        let reply = client.exchange(AUTH, &auth)?;
        if reply.len() < 20 || reply[4..20] == [0; 16] {
            return Err("incomplete Broadlink authentication");
        }
        client.session.id.copy_from_slice(&reply[..4]);
        client.session.key.copy_from_slice(&reply[4..20]);
        Ok(client)
    }

    fn exchange(&mut self, opcode: u8, payload: &[u8]) -> Result<Vec<u8>> {
        self.session.sequence = self.session.sequence.wrapping_add(1);
        self.socket
            .send(&self.session.encode(opcode, payload))
            .map_err(|_| "could not send Broadlink request")?;
        let mut bytes = [0; 1024];
        let length = self
            .socket
            .recv(&mut bytes)
            .map_err(|_| "Broadlink did not respond")?;
        self.session.decode(&mut bytes[..length], opcode + 0x84)
    }

    pub fn request(&mut self, payload: &[u8]) -> Result<Vec<u8>> {
        self.exchange(REQUEST, payload)
    }
}

#[cfg(test)]
pub mod fixture {
    use super::*;

    pub fn run(socket: &UdpSocket, handlers: impl IntoIterator<Item = fn(Vec<u8>) -> Vec<u8>>) {
        socket.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut session = Session::new([0; 6]);
        let mut buf = [0; 1024];
        let (len, peer) = socket.recv_from(&mut buf).unwrap();
        session.sequence = 1;
        let request = session.decode(&mut buf[..len], AUTH).unwrap();
        assert_eq!(&request[0x30..0x37], b"Test  1");
        let mut payload = [0; 20];
        payload[..4].copy_from_slice(b"KN01");
        payload[4..].fill(0x13);
        socket
            .send_to(&session.encode(0xe9, &payload), peer)
            .unwrap();
        session.id.copy_from_slice(b"KN01");
        session.key.fill(0x13);
        for handler in handlers {
            let (len, source) = socket.recv_from(&mut buf).unwrap();
            assert_eq!(source, peer);
            session.sequence += 1;
            let request = session.decode(&mut buf[..len], REQUEST).unwrap();
            socket
                .send_to(&session.encode(0xee, &handler(request)), peer)
                .unwrap();
        }
    }
}
