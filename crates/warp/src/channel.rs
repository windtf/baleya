//! How the two peers find each other: a private, encrypted topic on a public
//! MQTT broker.
//!
//! Both peers hold the same random seed. From it they derive, with HKDF under
//! separate labels, the topic's two levels and the encryption key. Anyone can
//! listen to every topic on a public broker, but without the seed they cannot
//! guess which topic is ours, read what is said on it, or forge a message.
//! Each message names its sender and carries a counter and a time, so a
//! replayed or stale message is dropped.
//!
//! Only this channel is encrypted. The punched packets themselves travel
//! plain: tampering with packets on the network is far harder than listening
//! to a public broker.

use anyhow::{Context, Result, anyhow};
use chacha20poly1305::aead::Aead;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use hkdf::Hkdf;
use rumqttc::{Client, Event, MqttOptions, Packet, QoS, Transport};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

pub const BROKER: (&str, u16) = ("broker.hivemq.com", 8883);
/// Messages older or newer than this are ignored.
const FRESH_MS: u64 = 120_000;

/// What the peers say to each other.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum Say {
    /// My public address for this attempt, and whether I have heard yours.
    Hello {
        attempt: u32,
        ip: std::net::Ipv4Addr,
        port: u16,
        heard_you: bool,
    },
    /// Both sides start sweeping at `start_ms`; packets carry `token`.
    Go {
        attempt: u32,
        start_ms: u64,
        token: u64,
    },
    /// How the attempt went, for the other side's log.
    Done { attempt: u32, connected: bool },
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    from: u8,
    counter: u64,
    sent_ms: u64,
    say: Say,
}

/// The topic and key both peers derive from the shared seed.
pub struct Secrets {
    pub topic: String,
    key: [u8; 32],
}

impl Secrets {
    pub fn derive(seed: &[u8]) -> Self {
        let hk = Hkdf::<Sha256>::new(Some(b"baleya-warp v1"), seed);
        let out = |label: &[u8]| {
            let mut okm = [0u8; 32];
            hk.expand(label, &mut okm)
                .expect("32 bytes is a valid length");
            okm
        };
        let top = hex(&out(b"topic top level")[..12]);
        let name = hex(&out(b"topic name")[..16]);
        Self {
            topic: format!("{top}/{name}"),
            key: out(b"message key"),
        }
    }

    fn seal(&self, plain: &[u8]) -> Vec<u8> {
        let cipher = ChaCha20Poly1305::new_from_slice(&self.key).expect("32-byte key");
        let nonce: [u8; 12] = rand::random();
        let mut out = nonce.to_vec();
        out.extend(
            cipher
                .encrypt(&Nonce::from(nonce), plain)
                .expect("encryption cannot fail"),
        );
        out
    }

    fn open(&self, sealed: &[u8]) -> Option<Vec<u8>> {
        let (nonce, body) = sealed.split_at_checked(12)?;
        let nonce: [u8; 12] = nonce.try_into().ok()?;
        let cipher = ChaCha20Poly1305::new_from_slice(&self.key).ok()?;
        cipher.decrypt(&Nonce::from(nonce), body).ok()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// One peer's end of the channel.
pub struct Channel {
    client: Client,
    incoming: Receiver<Vec<u8>>,
    secrets: Secrets,
    me: u8,
    counter: u64,
    last_seen: HashMap<u8, u64>,
}

impl Channel {
    /// Connects to the broker and subscribes to the derived topic.
    pub fn open(seed: &[u8], me: u8) -> Result<Self> {
        let secrets = Secrets::derive(seed);
        let id = format!("bw{}", hex(&rand::random::<[u8; 8]>()));
        let mut options = MqttOptions::new(id, BROKER.0, BROKER.1);
        options.set_keep_alive(Duration::from_secs(20));
        options.set_transport(Transport::tls_with_default_config());
        let (client, mut connection) = Client::new(options, 64);
        client
            .subscribe(secrets.topic.clone(), QoS::AtLeastOnce)
            .context("subscribing")?;
        let (tx, incoming) = channel();
        std::thread::spawn(move || {
            for event in connection.iter() {
                match event {
                    Ok(Event::Incoming(Packet::Publish(p))) => {
                        if tx.send(p.payload.to_vec()).is_err() {
                            return;
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("mqtt: {e}; reconnecting");
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
            }
        });
        Ok(Self {
            client,
            incoming,
            secrets,
            me,
            counter: 0,
            last_seen: HashMap::new(),
        })
    }

    pub fn say(&mut self, say: Say) -> Result<()> {
        self.counter += 1;
        let envelope = Envelope {
            from: self.me,
            counter: self.counter,
            sent_ms: crate::now_ms(),
            say,
        };
        let sealed = self.secrets.seal(&serde_json::to_vec(&envelope)?);
        self.client
            .publish(self.secrets.topic.clone(), QoS::AtLeastOnce, false, sealed)
            .map_err(|e| anyhow!("publishing: {e}"))
    }

    /// The next fresh message from the other peer, waiting up to `wait`.
    pub fn hear(&mut self, wait: Duration) -> Option<Say> {
        let deadline = Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let sealed = self.incoming.recv_timeout(left).ok()?;
            if let Some(say) = self.accept(&sealed) {
                return Some(say);
            }
        }
    }

    fn accept(&mut self, sealed: &[u8]) -> Option<Say> {
        let plain = self.secrets.open(sealed)?;
        let envelope: Envelope = serde_json::from_slice(&plain).ok()?;
        if envelope.from == self.me || crate::now_ms().abs_diff(envelope.sent_ms) > FRESH_MS {
            return None;
        }
        let last = self.last_seen.entry(envelope.from).or_insert(0);
        if envelope.counter <= *last {
            return None;
        }
        *last = envelope.counter;
        Some(envelope.say)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_seed_opens_a_message() {
        let a = Secrets::derive(&[1; 32]);
        let b = Secrets::derive(&[1; 32]);
        let other = Secrets::derive(&[2; 32]);
        assert_eq!(a.topic, b.topic);
        assert_ne!(a.topic, other.topic);
        let sealed = a.seal(b"hello");
        assert_eq!(b.open(&sealed).as_deref(), Some(&b"hello"[..]));
        assert_eq!(other.open(&sealed), None);
        let mut tampered = sealed.clone();
        *tampered.last_mut().unwrap() ^= 1;
        assert_eq!(b.open(&tampered), None);
    }
}
