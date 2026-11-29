use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::Error;

/// A 48-bit hardware address: how plugs are identified, since DHCP can move their IP.
///
/// Parses `AA:BB:CC:DD:EE:FF`, `aa-bb-cc-dd-ee-ff` and `aabbccddeeff`; displays as upper-case
/// with colons, the way the Kasa app shows it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Mac([u8; 6]);

impl Mac {
    /// The six bytes.
    #[must_use]
    pub fn octets(self) -> [u8; 6] {
        self.0
    }

    /// Finds this MAC anywhere in `text`, in any of the accepted spellings.
    ///
    /// Used on lookup output such as DHCP lease files and neighbour tables. Also accepts the
    /// short groups macOS `arp` prints, such as `0:0:5e:0:53:1`.
    #[must_use]
    pub fn appears_in(self, text: &str) -> bool {
        text.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
            .filter_map(|token| token.parse::<Mac>().ok().or_else(|| short_groups(token)))
            .any(|m| m == self)
    }
}

/// `0:0:5e:0:53:1`: colon-separated groups of one or two hex digits.
fn short_groups(token: &str) -> Option<Mac> {
    let groups: Vec<&str> = token.split(':').collect();
    if groups.len() != 6 {
        return None;
    }
    let mut bytes = [0u8; 6];
    for (byte, group) in bytes.iter_mut().zip(groups) {
        if !(1..=2).contains(&group.len()) || !group.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *byte = u8::from_str_radix(group, 16).ok()?;
    }
    Some(Mac(bytes))
}

impl FromStr for Mac {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || Error::BadMac(s.to_owned());
        let groups: Vec<&str> = match s.find([':', '-']) {
            Some(i) => s.split(s[i..].chars().next().unwrap_or(':')).collect(),
            None if s.len() == 12 => (0..6).filter_map(|i| s.get(i * 2..i * 2 + 2)).collect(),
            None => return Err(bad()),
        };
        if groups.len() != 6 {
            return Err(bad());
        }
        let mut bytes = [0u8; 6];
        for (byte, group) in bytes.iter_mut().zip(groups) {
            if group.len() != 2 || !group.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(bad());
            }
            *byte = u8::from_str_radix(group, 16).map_err(|_| bad())?;
        }
        Ok(Self(bytes))
    }
}

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, byte) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(":")?;
            }
            write!(f, "{byte:02X}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Serialize for Mac {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Mac {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Documentation-range MAC (RFC 7042), never a real device.
    const MAC: &str = "00:00:5E:00:53:01";

    #[test]
    fn parses_every_spelling() {
        let m: Mac = MAC.parse().unwrap();
        assert_eq!(m.to_string(), MAC);
        assert_eq!("00-00-5e-00-53-01".parse::<Mac>().unwrap(), m);
        assert_eq!("00005e005301".parse::<Mac>().unwrap(), m);
    }

    #[test]
    fn rejects_garbage() {
        for bad in [
            "",
            "00:00:5E:00:53",
            "00:00:5E:00:53:0G",
            "0:00:5E:00:53:011",
            "00:005E:00:53:01",
            "00:00-5E:00:53:01",
            "+0:00:5E:00:53:01",
        ] {
            assert!(bad.parse::<Mac>().is_err(), "{bad}");
        }
    }

    #[test]
    fn finds_itself_in_lookup_output() {
        let m: Mac = MAC.parse().unwrap();
        assert!(m.appears_in("1764370000 00:00:5e:00:53:01 192.0.2.10 plug 01:00:00:5e:00:53:01"));
        assert!(m.appears_in("192.0.2.10 dev br-iot lladdr 00:00:5e:00:53:01 REACHABLE"));
        assert!(!m.appears_in("192.0.2.11 dev br-iot lladdr 00:00:5e:00:53:02 STALE"));
    }
}
