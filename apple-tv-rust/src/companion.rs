// Wire reference: pyatv 0.17 Companion protocol and HAP Pair Verify.
use chacha20poly1305::{
    ChaCha20Poly1305, KeyInit,
    aead::{Aead, Payload},
};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hkdf::Hkdf;
use sha2::Sha512;
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    time::Duration,
};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::{
    Result,
    opack::{self, Value, map, text},
};

const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_MESSAGE: usize = 64 * 1024;
const VERIFY_START: u8 = 5;
const VERIFY_NEXT: u8 = 6;
const CONTROL: u8 = 8;

pub struct Credentials {
    device_key: VerifyingKey,
    device_id: Vec<u8>,
    client_key: SigningKey,
    client_id: Vec<u8>,
}

fn key_bytes(input: &str) -> Result<[u8; 32]> {
    let mut key = [0; 32];
    hex::decode_to_slice(input, &mut key).map_err(|_| "invalid Companion signing key")?;
    Ok(key)
}

fn identifier(input: &str) -> Result<Vec<u8>> {
    if input.is_empty() || input.len() > 256 {
        return Err("invalid Companion identity");
    }
    hex::decode(input).map_err(|_| "invalid Companion identity")
}

impl Credentials {
    pub fn parse(input: &str) -> Result<Self> {
        let parts: Vec<_> = input.split(':').collect();
        let [device_key, client_key, device_id, client_id] = parts.as_slice() else {
            return Err("expected verified Companion pairing");
        };
        Ok(Self {
            device_key: VerifyingKey::from_bytes(&key_bytes(device_key)?)
                .map_err(|_| "invalid Apple TV public key")?,
            device_id: identifier(device_id)?,
            client_key: SigningKey::from_bytes(&key_bytes(client_key)?),
            client_id: identifier(client_id)?,
        })
    }
}

fn tlv(fields: &[(u8, &[u8])]) -> Result<Vec<u8>> {
    let mut value = Vec::new();
    for (tag, bytes) in fields {
        value.extend([
            *tag,
            u8::try_from(bytes.len()).map_err(|_| "pairing field too long")?,
        ]);
        value.extend_from_slice(bytes);
    }
    Ok(value)
}

fn parse_tlv(mut bytes: &[u8]) -> Result<[Option<&[u8]>; 16]> {
    let mut fields = [None; 16];
    while let [tag, length, rest @ ..] = bytes {
        let len = usize::from(*length);
        let Some((field, next)) = rest.split_at_checked(len) else {
            return Err("truncated pairing field");
        };
        if let Some(slot) = fields.get_mut(usize::from(*tag)) {
            if slot.replace(field).is_some() {
                return Err("duplicate pairing field");
            }
        }
        bytes = next;
    }
    if !bytes.is_empty() {
        return Err("invalid pairing field");
    }
    if fields[7].is_some() {
        return Err("Apple TV rejected Companion pairing verification");
    }
    Ok(fields)
}

fn derive(salt: &[u8], secret: &[u8], label: &[u8]) -> Result<ChaCha20Poly1305> {
    let mut key = [0; 32];
    Hkdf::<Sha512>::new(Some(salt), secret)
        .expand(label, &mut key)
        .map_err(|_| "could not derive Companion key")?;
    Ok(ChaCha20Poly1305::new((&key).into()))
}

fn pairing_nonce(label: &[u8; 8]) -> [u8; 12] {
    let mut nonce = [0; 12];
    nonce[4..].copy_from_slice(label);
    nonce
}

fn counter_nonce(counter: u64) -> [u8; 12] {
    let mut nonce = [0; 12];
    nonce[..8].copy_from_slice(&counter.to_le_bytes());
    nonce
}

struct Transport {
    socket: TcpStream,
    send_cipher: Option<ChaCha20Poly1305>,
    receive_cipher: Option<ChaCha20Poly1305>,
    sent: u64,
    received: u64,
}

impl Transport {
    fn send(&mut self, kind: u8, value: Value) -> Result<()> {
        let plain = opack::encode(&value)?;
        let size = plain.len() + if self.send_cipher.is_some() { 16 } else { 0 };
        if size > MAX_MESSAGE {
            return Err("Companion message exceeds limit");
        }
        let mut header = (size as u32).to_be_bytes();
        header[0] = kind;
        let outgoing = if let Some(cipher) = &self.send_cipher {
            let nonce = counter_nonce(self.sent);
            self.sent += 1;
            cipher
                .encrypt(
                    (&nonce).into(),
                    Payload {
                        msg: &plain,
                        aad: &header,
                    },
                )
                .map_err(|_| "could not encrypt Companion message")?
        } else {
            plain
        };
        self.socket
            .write_all(&header)
            .and_then(|()| self.socket.write_all(&outgoing))
            .map_err(|_| "could not send Companion message")
    }

    fn receive(&mut self) -> Result<(u8, Option<Value>)> {
        let mut header = [0; 4];
        self.socket
            .read_exact(&mut header)
            .map_err(|_| "Companion response header unavailable")?;
        let size = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        if size == 0 {
            return Ok((header[0], None));
        }
        if size > MAX_MESSAGE {
            return Err("Companion response too large");
        }
        let mut response = vec![0; size];
        self.socket
            .read_exact(&mut response)
            .map_err(|_| "incomplete Companion response")?;
        if let Some(cipher) = &self.receive_cipher {
            let nonce = counter_nonce(self.received);
            self.received += 1;
            response = cipher
                .decrypt(
                    (&nonce).into(),
                    Payload {
                        msg: &response,
                        aad: &header,
                    },
                )
                .map_err(|_| "Companion message authentication failed")?;
        }
        Ok((header[0], Some(opack::decode(&response)?)))
    }

    fn verify_reply(&mut self) -> Result<Value> {
        match self.receive()? {
            (VERIFY_NEXT, Some(value)) => Ok(value),
            _ => Err("unexpected Apple TV verification frame"),
        }
    }
}

pub struct Client {
    transport: Transport,
    transaction: u64,
}

impl Client {
    pub fn connect(address: SocketAddr, credentials: &Credentials) -> Result<Self> {
        let socket = TcpStream::connect_timeout(&address, TIMEOUT)
            .map_err(|_| "could not connect to Apple TV Companion")?;
        socket
            .set_read_timeout(Some(TIMEOUT))
            .and_then(|()| socket.set_write_timeout(Some(TIMEOUT)))
            .map_err(|_| "could not set Apple TV timeout")?;
        let mut transport = Transport {
            socket,
            send_cipher: None,
            receive_cipher: None,
            sent: 0,
            received: 0,
        };
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce).map_err(|_| "could not create Apple TV session key")?;
        let secret = StaticSecret::from(nonce);
        let public = PublicKey::from(&secret).to_bytes();
        let initiation = tlv(&[(6, &[1]), (3, &public)])?;
        transport.send(
            VERIFY_START,
            map([
                ("_pd", Value::Bytes(initiation)),
                ("_auTy", Value::Number(4)),
            ]),
        )?;

        let reply = transport.verify_reply()?;
        let fields = parse_tlv(
            reply
                .get("_pd")
                .and_then(Value::bytes)
                .ok_or("missing Companion pairing data")?,
        )?;
        if fields[6] != Some(&[2]) {
            return Err("unexpected Apple TV pairing step");
        }
        let device_public: [u8; 32] = fields[3]
            .and_then(|field| field.try_into().ok())
            .ok_or("missing Apple TV session key")?;
        let key = secret.diffie_hellman(&PublicKey::from(device_public));
        if !key.was_contributory() {
            return Err("invalid Apple TV session key");
        }
        let verify_key = derive(
            b"Pair-Verify-Encrypt-Salt",
            key.as_bytes(),
            b"Pair-Verify-Encrypt-Info",
        )?;
        let encrypted = fields[5].ok_or("missing Apple TV verification proof")?;
        let proof = verify_key
            .decrypt((&pairing_nonce(b"PV-Msg02")).into(), encrypted)
            .map_err(|_| "invalid Apple TV verification proof")?;
        let fields = parse_tlv(&proof)?;
        if fields[1] != Some(credentials.device_id.as_slice()) {
            return Err("Apple TV identity does not match existing pairing");
        }
        let signature = fields[10]
            .and_then(|data| Signature::from_slice(data).ok())
            .ok_or("missing Apple TV signature")?;
        let signed = [
            device_public.as_slice(),
            credentials.device_id.as_slice(),
            &public,
        ]
        .concat();
        credentials
            .device_key
            .verify_strict(&signed, &signature)
            .map_err(|_| "Apple TV signature verification failed")?;

        let signed = [
            public.as_slice(),
            credentials.client_id.as_slice(),
            &device_public,
        ]
        .concat();
        let signature = credentials.client_key.sign(&signed).to_bytes();
        let proof = tlv(&[(1, &credentials.client_id), (10, &signature)])?;
        let proof = verify_key
            .encrypt((&pairing_nonce(b"PV-Msg03")).into(), proof.as_ref())
            .map_err(|_| "could not create Companion verification proof")?;
        let final_message = tlv(&[(6, &[3]), (5, &proof)])?;
        transport.send(VERIFY_NEXT, map([("_pd", Value::Bytes(final_message))]))?;
        let reply = transport.verify_reply()?;
        let fields = parse_tlv(
            reply
                .get("_pd")
                .and_then(Value::bytes)
                .ok_or("missing final Apple TV pairing status")?,
        )?;
        if fields[6] != Some(&[4]) {
            return Err("Apple TV did not finish pairing verification");
        }
        transport.send_cipher = Some(derive(b"", key.as_bytes(), b"ClientEncrypt-main")?);
        transport.receive_cipher = Some(derive(b"", key.as_bytes(), b"ServerEncrypt-main")?);
        let transaction = 1024 + u64::from(u16::from_le_bytes([nonce[0], nonce[1]]));
        Ok(Self {
            transport,
            transaction,
        })
    }

    fn request(&mut self, name: &str, values: Value) -> Result<Value> {
        let transaction = self.transaction;
        self.transaction += 1;
        self.transport.send(
            CONTROL,
            map([
                ("_i", text(name)),
                ("_t", Value::Number(2)),
                ("_c", values),
                ("_x", Value::Number(transaction)),
            ]),
        )?;
        for _ in 0..24 {
            let (CONTROL, Some(response)) = self.transport.receive()? else {
                continue;
            };
            if response.get("_x").and_then(Value::number) != Some(transaction)
                || response.get("_t").and_then(Value::number) != Some(3)
            {
                continue;
            }
            if response.get("_em").is_some() {
                return Err("Apple TV rejected Companion command");
            }
            return Ok(response);
        }
        Err("Apple TV did not acknowledge Companion command")
    }

    pub fn identify(&mut self, credentials: &Credentials) -> Result<()> {
        let id = std::str::from_utf8(&credentials.client_id)
            .map_err(|_| "non-text Companion client identifier")?;
        self.request(
            "_systemInfo",
            map([
                ("_bf", Value::Number(0)),
                ("_cf", Value::Number(512)),
                ("_clFl", Value::Number(128)),
                ("_i", text(id)),
                ("_idsID", Value::Bytes(credentials.client_id.clone())),
                ("_pubID", text("02:00:00:00:00:01")),
                ("_sf", Value::Number(256)),
                ("_sv", text("170.18")),
                ("model", text("iPhone10,6")),
                ("name", text("Keenetic")),
            ]),
        )?;
        Ok(())
    }

    pub fn sleep(&mut self) -> Result<()> {
        const SERVICE: &str = "com.apple.tvremoteservices";
        let mut random = [0; 4];
        getrandom::fill(&mut random).map_err(|_| "could not create Apple TV session identifier")?;
        let local = u64::from(u32::from_le_bytes(random));
        let response = self.request(
            "_sessionStart",
            map([("_srvT", text(SERVICE)), ("_sid", Value::Number(local))]),
        )?;
        let remote = response
            .get("_c")
            .and_then(|value| value.get("_sid"))
            .and_then(Value::number)
            .filter(|id| *id <= u64::from(u32::MAX))
            .ok_or("invalid Apple TV session acknowledgement")?;
        let result = self.request(
            "_hidC",
            map([("_hBtS", Value::Number(2)), ("_hidC", Value::Number(12))]),
        );
        // Once Sleep is acknowledged, tvOS may close the session before a stop can return.
        if result.is_ok() {
            let _ = self.request(
                "_sessionStop",
                map([
                    ("_srvT", text(SERVICE)),
                    ("_sid", Value::Number((remote << 32) | local)),
                ]),
            );
        }
        result.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};

    fn expect_frame(transport: &mut Transport, kind: u8) -> Value {
        let (received, message) = transport.receive().unwrap();
        assert_eq!(received, kind);
        message.unwrap()
    }

    fn answer_request(
        transport: &mut Transport,
        command: &str,
        handle: impl FnOnce(&Value) -> Value,
    ) {
        let message = expect_frame(transport, CONTROL);
        assert_eq!(message.get("_i").and_then(Value::text), Some(command));
        assert_eq!(message.get("_t").and_then(Value::number), Some(2));
        let response = handle(message.get("_c").unwrap());
        transport
            .send(
                CONTROL,
                map([
                    ("_t", Value::Number(3)),
                    ("_c", response),
                    ("_x", message.get("_x").unwrap().clone()),
                ]),
            )
            .unwrap();
    }

    #[test]
    fn verifies_existing_pairing_then_sends_one_encrypted_sleep_request() {
        let server_signing = SigningKey::from_bytes(&[16; 32]);
        let client_signing = SigningKey::from_bytes(&[32; 32]);
        let client_public = client_signing.verifying_key();
        let credentials = Credentials {
            device_key: server_signing.verifying_key(),
            device_id: b"apple-tv-fixture".to_vec(),
            client_key: client_signing,
            client_id: b"keenetic-client-fixture".to_vec(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let peer = thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(TIMEOUT)).unwrap();
            let mut transport = Transport {
                socket,
                send_cipher: None,
                receive_cipher: None,
                sent: 0,
                received: 0,
            };
            let frame = expect_frame(&mut transport, VERIFY_START);
            let fields = parse_tlv(frame.get("_pd").and_then(Value::bytes).unwrap()).unwrap();
            assert_eq!(fields[6], Some(&[1][..]));
            let client_ephemeral: [u8; 32] = fields[3].unwrap().try_into().unwrap();

            let secret = StaticSecret::from([42; 32]);
            let public = PublicKey::from(&secret).to_bytes();
            let shared = secret.diffie_hellman(&PublicKey::from(client_ephemeral));
            let cipher = derive(
                b"Pair-Verify-Encrypt-Salt",
                shared.as_bytes(),
                b"Pair-Verify-Encrypt-Info",
            )
            .unwrap();
            let signed = [public.as_slice(), b"apple-tv-fixture", &client_ephemeral].concat();
            let signature = server_signing.sign(&signed).to_bytes();
            let plaintext = tlv(&[(1, b"apple-tv-fixture"), (10, &signature)]).unwrap();
            let proof = cipher
                .encrypt((&pairing_nonce(b"PV-Msg02")).into(), plaintext.as_ref())
                .unwrap();
            let challenge = tlv(&[(6, &[2]), (3, &public), (5, &proof)]).unwrap();
            transport
                .send(VERIFY_NEXT, map([("_pd", Value::Bytes(challenge))]))
                .unwrap();
            let frame = expect_frame(&mut transport, VERIFY_NEXT);
            let fields = parse_tlv(frame.get("_pd").and_then(Value::bytes).unwrap()).unwrap();
            assert_eq!(fields[6], Some(&[3][..]));
            let proof = cipher
                .decrypt((&pairing_nonce(b"PV-Msg03")).into(), fields[5].unwrap())
                .unwrap();
            let fields = parse_tlv(&proof).unwrap();
            assert_eq!(fields[1], Some(b"keenetic-client-fixture".as_slice()));
            let signed = [
                client_ephemeral.as_slice(),
                b"keenetic-client-fixture",
                &public,
            ]
            .concat();
            client_public
                .verify_strict(
                    &signed,
                    &Signature::from_slice(fields[10].unwrap()).unwrap(),
                )
                .unwrap();
            transport
                .send(
                    VERIFY_NEXT,
                    map([("_pd", Value::Bytes(tlv(&[(6, &[4])]).unwrap()))]),
                )
                .unwrap();
            transport.send_cipher =
                Some(derive(b"", shared.as_bytes(), b"ServerEncrypt-main").unwrap());
            transport.receive_cipher =
                Some(derive(b"", shared.as_bytes(), b"ClientEncrypt-main").unwrap());

            answer_request(&mut transport, "_systemInfo", |message| {
                assert_eq!(
                    message.get("_idsID").and_then(Value::bytes),
                    Some(b"keenetic-client-fixture".as_slice())
                );
                map([])
            });
            let mut local = 0;
            answer_request(&mut transport, "_sessionStart", |message| {
                local = message.get("_sid").and_then(Value::number).unwrap();
                map([("_sid", Value::Number(17))])
            });
            answer_request(&mut transport, "_hidC", |message| {
                assert_eq!(message.get("_hBtS").and_then(Value::number), Some(2));
                assert_eq!(message.get("_hidC").and_then(Value::number), Some(12));
                map([])
            });
            answer_request(&mut transport, "_sessionStop", |message| {
                assert_eq!(
                    message.get("_sid").and_then(Value::number),
                    Some((17 << 32) | local)
                );
                map([])
            });
        });
        let mut device = Client::connect(address, &credentials).unwrap();
        device.identify(&credentials).unwrap();
        device.sleep().unwrap();
        peer.join().unwrap();
    }
}
