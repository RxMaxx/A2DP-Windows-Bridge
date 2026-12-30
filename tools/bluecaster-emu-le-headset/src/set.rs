//! A member of a coordinated set, as the two earbuds of a pair are: the
//! Coordinated Set Identification Service (CSIS 1.0).

use std::time::{SystemTime, UNIX_EPOCH};

use bluecaster_emu_host::gatt_server::{Characteristic, Service, property};
use bluecaster_emu_host::{Host, data, private_address, set_key_for};

const IDENTIFICATION: u16 = 0x1846;
const KEY: u16 = 0x2B84;
const SIZE: u16 = 0x2B85;
const LOCK: u16 = 0x2B86;
const RANK: u16 = 0x2B87;

const SET_IDENTIFIER: u8 = 0x2E;
/// The key of all sets, as it is sent: the lowest byte first
const SET_KEY: [u8; 16] = 0xA2D0_B0E0_C515_0001_A2D0_B0E0_C515_0002_u128.to_be_bytes();

const UNLOCKED: u8 = 1;
const LOCKED: u8 = 2;

/// Of the service (5.4)
mod error {
    pub const LOCK_DENIED: u8 = 0x80;
    pub const RELEASE_NOT_ALLOWED: u8 = 0x81;
    pub const INVALID_VALUE: u8 = 0x82;
    pub const ALREADY_GRANTED: u8 = 0x84;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Member {
    /// The key is only good for those who are paired with it
    pub encrypted: bool,
    pub size: u8,
    pub rank: u8,
    /// It says in its advertisements that it is one of a set
    pub shown: bool,
    pub lock: Option<Lock>,
}

/// Only one client at a time may change the set
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Lock {
    /// How many requests are denied, as if another client had it
    pub denied: u32,
    /// The link of the client that has it
    holder: Option<u16>,
}

impl Lock {
    pub fn denying(denied: u32) -> Lock {
        Lock { denied, holder: None }
    }

    /// Returns what happened, and the error for the client
    fn write(&mut self, link: u16, value: &[u8]) -> (&'static str, Result<(), u8>) {
        match value {
            [LOCKED] if self.denied > 0 => {
                self.denied -= 1;
                ("denied, another coordinator holds it", Err(error::LOCK_DENIED))
            }
            [LOCKED] if self.holder == Some(link) => ("already granted", Err(error::ALREADY_GRANTED)),
            [LOCKED] if self.holder.is_some() => ("denied", Err(error::LOCK_DENIED)),
            [LOCKED] => {
                self.holder = Some(link);
                ("locked by BlueCaster", Ok(()))
            }
            [UNLOCKED] if self.holder != Some(link) => ("release not allowed", Err(error::RELEASE_NOT_ALLOWED)),
            [UNLOCKED] => {
                self.holder = None;
                ("released by BlueCaster", Ok(()))
            }
            _ => ("invalid value", Err(error::INVALID_VALUE)),
        }
    }

    fn value(&self) -> u8 {
        if self.holder.is_some() { LOCKED } else { UNLOCKED }
    }
}

/// The time goes with it: the test puts what several devices say in order
fn lock_line(what: &str) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    format!("CSIS lock at {}.{:06}: {what}", now.as_secs(), now.subsec_micros())
}

/// The service and what it knows
pub struct Set {
    member: Member,
    key: u16,
    lock: Option<u16>,
}

impl Set {
    pub fn offer(host: &mut Host, member: Member) -> Set {
        const TOLD: u8 = property::READ | property::NOTIFY;
        let value = |uuid, properties, value| Characteristic {
            uuid,
            properties,
            protected: true,
            value,
            descriptors: Vec::new(),
        };
        let mut characteristics = vec![
            value(KEY, TOLD, [&[1], &SET_KEY[..]].concat()),
            value(SIZE, TOLD, vec![member.size]),
            value(RANK, property::READ, vec![member.rank]),
        ];
        if let Some(lock) = member.lock {
            characteristics.push(value(LOCK, TOLD | property::WRITE, vec![lock.value()]));
        }
        let handles = host.add_service(Service { uuid: IDENTIFICATION, characteristics });
        let lock = handles.get(3).copied();
        lock.into_iter().for_each(|lock| host.ask_before_writing(lock));
        Set { member, key: handles[0], lock }
    }

    /// The link has a key: the one of the set can be hidden with it
    pub fn encrypted(&self, host: &mut Host, link: u16) {
        if self.member.encrypted
            && let Some(key) = host.long_term_key(link)
        {
            let mut hidden = set_key_for(&key, &highest_first());
            hidden.reverse();
            host.store_value(self.key, &[&[0], &hidden[..]].concat());
        }
    }

    /// What there is to say if this was the key
    pub fn read(&self, handle: u16) -> Option<String> {
        let kind = if self.member.encrypted { "encrypted" } else { "plaintext" };
        (handle == self.key).then(|| format!("CSIS SIRK read ({kind})"))
    }

    /// Returns None if the write is not for the set
    pub fn write(&mut self, host: &mut Host, link: u16, handle: u16, value: &[u8]) -> Option<String> {
        let lock = self.member.lock.as_mut().filter(|_| self.lock == Some(handle))?;
        let (what, result) = lock.write(link, value);
        host.answer_write(link, handle, result);
        host.store_value(handle, &[lock.value()]);
        Some(lock_line(what))
    }

    pub fn disconnected(&mut self, host: &mut Host, link: u16) -> Option<String> {
        let lock = self.member.lock.as_mut()?;
        lock.holder.take_if(|holder| *holder == link)?;
        host.store_value(self.lock?, &[lock.value()]);
        Some(lock_line("released, its holder disconnected"))
    }
}

fn highest_first() -> [u8; 16] {
    let mut key = SET_KEY;
    key.reverse();
    key
}

/// The field of the advertisement by which a member is found (4.8): made as
/// private addresses are
pub fn identifier() -> Vec<u8> {
    data::field(SET_IDENTIFIER, &private_address(&highest_first()).to_wire())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_client_has_the_lock() {
        let mut lock = Lock::denying(1);
        for (link, value, result, after) in [
            (1, LOCKED, Err(error::LOCK_DENIED), UNLOCKED),
            (1, UNLOCKED, Err(error::RELEASE_NOT_ALLOWED), UNLOCKED),
            (1, LOCKED, Ok(()), LOCKED),
            (1, LOCKED, Err(error::ALREADY_GRANTED), LOCKED),
            (2, LOCKED, Err(error::LOCK_DENIED), LOCKED),
            (2, UNLOCKED, Err(error::RELEASE_NOT_ALLOWED), LOCKED),
            (1, 3, Err(error::INVALID_VALUE), LOCKED),
            (1, UNLOCKED, Ok(()), UNLOCKED),
        ] {
            assert_eq!((lock.write(link, &[value]).1, lock.value()), (result, after), "{link} {value}");
        }
    }

    #[test]
    fn members_are_known_by_the_key() {
        let shown = identifier();
        assert_eq!((shown.len(), shown[0], shown[1]), (8, 7, SET_IDENTIFIER));
        assert_eq!(shown[7] >> 6, 1, "as in a private address");
        assert_ne!(shown, identifier());
    }
}
