//! Device identity: which viewer devices may attach to the session, and
//! what they may do there (Stage 2).
//!
//! - **Devices** are known by their key: the SHA-256 of the certificate the
//!   device presents in its TLS handshake (the transport adapter computes it;
//!   TLS proves the device holds the certificate's private key). Each paired
//!   device has a name and a role: control (everything) or view (watch only:
//!   no input, resizing, closing, clipboard or control requests).
//! - **Pairing** a new device takes a one-time code made on a device that
//!   may already control the session (`hostctl pair`): the new device sends
//!   it in its Hello, and its key is paired with the code's role. Codes expire
//!   after [`CODE_LIFETIME_US`]; after [`MAX_FAILURES`] wrong codes every
//!   pending code is void, so they can't be guessed.
//! - **The local proof**: a secret the host keeps in the user's private
//!   runtime directory. A device that presents it runs as the same user on
//!   this machine, and is admitted as control (paired on the way), so local
//!   viewers and hostctl need no pairing step.
//! - **Revocation** removes a device; its live connections are closed by the
//!   session.
//!
//! Pure: time comes in as microseconds, and the randomness of codes from a
//! secret seed given at construction (the host draws it from the OS).

use sha2::{Digest, Sha256};

/// A device's key: the SHA-256 of its certificate.
pub type DeviceKey = [u8; 32];

/// The most paired devices; pairing another is refused.
pub const MAX_DEVICES: usize = 256;
/// The most pairing codes pending at once; making another voids the oldest.
pub const MAX_CODES: usize = 8;
/// How long a pairing code is good for.
pub const CODE_LIFETIME_US: u64 = 5 * 60 * 1_000_000;
/// Wrong codes after which every pending code is void.
pub const MAX_FAILURES: u32 = 5;
/// The longest device name kept, in bytes.
pub const MAX_NAME: usize = 64;

/// What a device may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Everything: input, sizes, closing, the clipboard, control requests.
    Control,
    /// Watch only.
    View,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub key: DeviceKey,
    pub name: String,
    pub role: Role,
    /// When it was paired (the host's clock, µs; 0 if unknown).
    pub paired_at: u64,
}

impl Device {
    /// The short id people type (`hostctl revoke`): the key's first 8 bytes in hex.
    pub fn id(&self) -> String {
        short_id(&self.key)
    }
}

/// A device key's short id.
pub fn short_id(key: &DeviceKey) -> String {
    key[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Why a device wasn't admitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It presented no certificate.
    NoKey,
    /// It isn't paired, and brought no valid code or proof.
    NotPaired,
    /// Its pairing code is wrong or expired.
    BadCode,
    /// The session has [`MAX_DEVICES`] devices already.
    TooMany,
}

impl core::fmt::Display for Refusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Refusal::NoKey => "the device presented no certificate",
            Refusal::NotPaired => "the device isn't paired (pair it with a code from `hostctl pair`)",
            Refusal::BadCode => "the pairing code is wrong or has expired",
            Refusal::TooMany => "too many paired devices",
        })
    }
}

/// A device let in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Admitted {
    pub role: Role,
    /// It was paired just now (the devices changed: store them).
    pub paired: bool,
}

#[derive(Clone, Debug)]
struct Code {
    code: String,
    role: Role,
    name: String,
    expires: u64,
}

pub struct Identity {
    /// Bound: MAX_DEVICES; pairing another is refused (Refusal::TooMany).
    devices: Vec<Device>,
    /// Bound: MAX_CODES; making another voids the oldest.
    codes: Vec<Code>,
    failures: u32,
    seed: [u8; 32],
    minted: u64,
    local_proof: [u8; 32],
}

impl Identity {
    /// The paired `devices` (loaded from storage), the secret `seed` codes are
    /// derived from, and the local proof local devices present.
    pub fn new(mut devices: Vec<Device>, seed: [u8; 32], local_proof: [u8; 32]) -> Identity {
        devices.truncate(MAX_DEVICES);
        Identity { devices, codes: Vec::new(), failures: 0, seed, minted: 0, local_proof }
    }

    pub fn devices(&self) -> &[Device] {
        &self.devices
    }

    pub fn role(&self, key: &DeviceKey) -> Option<Role> {
        self.devices.iter().find(|d| d.key == *key).map(|d| d.role)
    }

    /// Whether a device with `key`, presenting `proof` and `code` (either may
    /// be empty), may attach, and as what. `name` is what it calls itself.
    pub fn admit(&mut self, key: Option<&DeviceKey>, proof: &[u8], code: &str, name: &str, now: u64) -> Result<Admitted, Refusal> {
        let key = key.ok_or(Refusal::NoKey)?;
        self.codes.retain(|c| c.expires > now);
        if let Some(role) = self.role(key) {
            return Ok(Admitted { role, paired: false });
        }
        let (role, name) = if !proof.is_empty() && same(proof, &self.local_proof) {
            (Role::Control, name.to_string())
        } else if !code.is_empty() {
            match self.codes.iter().position(|c| same(c.code.as_bytes(), normalise(code).as_bytes())) {
                Some(i) => {
                    let c = self.codes.remove(i);
                    self.failures = 0;
                    (c.role, if c.name.is_empty() { name.to_string() } else { c.name })
                }
                None => {
                    self.failures += 1;
                    if self.failures >= MAX_FAILURES {
                        self.codes.clear();
                        self.failures = 0;
                    }
                    return Err(Refusal::BadCode);
                }
            }
        } else {
            return Err(Refusal::NotPaired);
        };
        if self.devices.len() >= MAX_DEVICES {
            return Err(Refusal::TooMany);
        }
        let name: String = name.chars().filter(|c| !c.is_control()).collect::<String>();
        let name = truncate(&name, MAX_NAME);
        self.devices.push(Device { key: *key, name, role, paired_at: now });
        Ok(Admitted { role, paired: true })
    }

    /// A new one-time pairing code for a device to be paired as `role`
    /// (named `name`, if given), good until [`CODE_LIFETIME_US`] from `now`.
    pub fn new_code(&mut self, role: Role, name: &str, now: u64) -> String {
        self.minted += 1;
        let mut hash = Sha256::new();
        hash.update(self.seed);
        hash.update(b"pairing code");
        hash.update(self.minted.to_le_bytes());
        let digest = hash.finalize();
        let code = base32(&digest[..10]);
        if self.codes.len() >= MAX_CODES {
            self.codes.remove(0);
        }
        self.codes.push(Code { code: code.clone(), role, name: truncate(name, MAX_NAME), expires: now + CODE_LIFETIME_US });
        // Four groups of four: easy to read out and type.
        code.as_bytes().chunks(4).map(|c| std::str::from_utf8(c).unwrap_or_default()).collect::<Vec<_>>().join("-")
    }

    /// Unpairs the device whose short id (or key, in hex) starts with
    /// `id`; its key, if exactly one matched.
    pub fn revoke(&mut self, id: &str) -> Option<DeviceKey> {
        let id = id.to_ascii_lowercase();
        let hex = |k: &DeviceKey| k.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let matching: Vec<usize> =
            (0..self.devices.len()).filter(|&i| !id.is_empty() && hex(&self.devices[i].key).starts_with(&id)).collect();
        let [i] = matching[..] else { return None };
        Some(self.devices.remove(i).key)
    }
}

/// Codes compare without the dashes and spaces people type, upper-cased.
fn normalise(code: &str) -> String {
    code.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect()
}

/// Equal, in time that doesn't depend on where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn truncate(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// RFC 4648 base32 without padding, over bytes whose count makes whole letters (10 bytes: 16).
fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::new();
    let (mut buffer, mut bits) = (0u32, 0);
    for &b in bytes {
        buffer = (buffer << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((buffer >> bits) & 31) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROOF: [u8; 32] = [7; 32];

    fn identity() -> Identity {
        Identity::new(Vec::new(), [1; 32], PROOF)
    }

    #[test]
    fn unknown_devices_are_refused_and_local_ones_admitted_as_control() {
        let mut id = identity();
        assert_eq!(id.admit(None, &PROOF, "", "laptop", 0), Err(Refusal::NoKey));
        assert_eq!(id.admit(Some(&[2; 32]), b"", "", "stranger", 0), Err(Refusal::NotPaired));
        assert_eq!(id.admit(Some(&[2; 32]), &[8; 32], "", "stranger", 0), Err(Refusal::NotPaired), "a wrong proof");
        assert_eq!(id.admit(Some(&[3; 32]), &PROOF, "", "laptop", 0), Ok(Admitted { role: Role::Control, paired: true }));
        assert_eq!(id.admit(Some(&[3; 32]), b"", "", "laptop", 5), Ok(Admitted { role: Role::Control, paired: false }), "remembered");
        assert_eq!(id.devices()[0].name, "laptop");
    }

    #[test]
    fn a_code_pairs_one_device_once_with_its_role_until_it_expires() {
        let mut id = identity();
        let code = id.new_code(Role::View, "phone", 0);
        assert_eq!(code.len(), 19, "four groups of four: {code}");
        let typed = code.to_lowercase().replace('-', " ");
        assert_eq!(id.admit(Some(&[4; 32]), b"", &typed, "my phone", 10), Ok(Admitted { role: Role::View, paired: true }));
        assert_eq!(id.devices()[0].name, "phone", "the name given with the code");
        assert_eq!(id.admit(Some(&[5; 32]), b"", &code, "another", 10), Err(Refusal::BadCode), "once only");
        let late = id.new_code(Role::Control, "", 0);
        assert_eq!(id.admit(Some(&[6; 32]), b"", &late, "late", CODE_LIFETIME_US + 1), Err(Refusal::BadCode), "expired");
    }

    #[test]
    fn guessing_voids_every_pending_code() {
        let mut id = identity();
        let code = id.new_code(Role::Control, "", 0);
        for i in 0..MAX_FAILURES {
            assert_eq!(id.admit(Some(&[9; 32]), b"", &format!("WRONG{i}"), "guesser", 1), Err(Refusal::BadCode));
        }
        assert_eq!(id.admit(Some(&[10; 32]), b"", &code, "owner", 2), Err(Refusal::BadCode), "the real code is void now");
    }

    #[test]
    fn codes_differ_and_are_bounded() {
        let mut id = identity();
        let codes: Vec<String> = (0..MAX_CODES + 2).map(|_| id.new_code(Role::View, "", 0)).collect();
        let distinct: std::collections::BTreeSet<&String> = codes.iter().collect();
        assert_eq!(distinct.len(), codes.len());
        assert_eq!(id.admit(Some(&[1; 32]), b"", &codes[0], "", 0), Err(Refusal::BadCode), "the oldest was voided");
        assert!(id.admit(Some(&[1; 32]), b"", &codes[MAX_CODES + 1], "", 0).is_ok());
        assert_ne!(Identity::new(Vec::new(), [2; 32], PROOF).new_code(Role::View, "", 0), codes[0], "another seed, other codes");
    }

    #[test]
    fn revoking_by_short_id() {
        let mut id = identity();
        id.admit(Some(&[0xab; 32]), &PROOF, "", "a", 0).unwrap();
        id.admit(Some(&[0xac; 32]), &PROOF, "", "b", 0).unwrap();
        assert_eq!(id.revoke("a"), None, "ambiguous");
        assert_eq!(id.revoke(""), None);
        assert_eq!(id.revoke(&id.devices()[0].id()), Some([0xab; 32]));
        assert_eq!(id.role(&[0xab; 32]), None);
        assert_eq!(id.devices().len(), 1);
    }

    #[test]
    fn devices_are_bounded() {
        let devices =
            (0..MAX_DEVICES).map(|i| Device { key: [i as u8; 32], name: String::new(), role: Role::View, paired_at: 0 }).collect();
        let mut id = Identity::new(devices, [1; 32], PROOF);
        let mut key = [0u8; 32];
        key[31] = 1;
        key[0] = 255;
        key[1] = 255;
        assert_eq!(id.admit(Some(&key), &PROOF, "", "one more", 0), Err(Refusal::TooMany));
    }

    proptest::proptest! {
        /// Whatever is typed, only a pending code pairs, and names stay short.
        #[test]
        fn only_real_codes_pair(guess in "[A-Za-z0-9 -]{0,24}", name in ".{0,200}") {
            let mut id = identity();
            let code = id.new_code(Role::View, "", 0);
            let result = id.admit(Some(&[42; 32]), b"", &guess, &name, 1);
            let real = normalise(&guess) == normalise(&code);
            proptest::prop_assert_eq!(result.is_ok(), real);
            if real {
                proptest::prop_assert!(id.devices()[0].name.len() <= MAX_NAME);
            }
        }
    }
}
