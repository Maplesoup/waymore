//! The host's state that outlives it, in a directory of small files:
//!
//! - `devices`: paired devices, one per line: the device's key in hex, its
//!   role (`control` or `view`), when it was paired (µs on the host's clock
//!   then) and its name, separated by tabs.
//! - `grants`: capability grants until revoked, one per line: the app id,
//!   the capability's name (`screen-capture`), the apps it reaches if only
//!   some (draft 25; their ids joined by commas) and the program it's for if
//!   one (draft 26), separated by tabs. Grants for a while aren't kept.
//! - `records`: the session's theme and accessibility settings, as their
//!   protobuf encodings, each after its length (4 bytes, little-endian).
//!
//! Each written whole to a temporary file and renamed over the old one,
//! readable only by the user.

use std::{
    io::Write,
    path::{Path, PathBuf},
};

use pw_identity::{Device, Role};
use pw_session::ports::HostStore;

/// Where the host keeps its state: `$XDG_STATE_HOME/post-wayland`, else
/// `~/.local/state/post-wayland`.
pub fn default_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local").join("state")))
        .map(|d| d.join("post-wayland"))
}

/// The theme and accessibility settings in `path`, if it holds both whole.
pub fn load_records(path: &Path) -> Option<(pw_proto::common::Theme, pw_proto::common::AccessibilitySettings)> {
    use prost::Message;
    let bytes = std::fs::read(path).ok()?;
    let mut rest = bytes.as_slice();
    let mut next = || -> Option<&[u8]> {
        let len = u32::from_le_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let part = rest.get(4..4 + len)?;
        rest = &rest[4 + len..];
        Some(part)
    };
    let theme = pw_proto::common::Theme::decode(next()?).ok()?;
    let settings = pw_proto::common::AccessibilitySettings::decode(next()?).ok()?;
    Some((theme, settings))
}

/// The grants in `path` (none if it doesn't exist; lines that don't parse are skipped).
pub fn load_grants(path: &Path) -> Vec<pw_permissions::Grant> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    text.lines()
        .filter_map(|l| {
            let mut fields = l.split('\t');
            let (app, cap, apps, program) = (fields.next()?, fields.next()?, fields.next().unwrap_or(""), fields.next().unwrap_or(""));
            let capability = pw_permissions::by_name(cap)?;
            let mut grant = pw_permissions::Grant::lasting(app, capability);
            grant.scope.apps = apps.split(',').filter(|a| !a.is_empty()).take(pw_permissions::MAX_SCOPE_APPS).map(String::from).collect();
            grant.scope.program = program.chars().take(pw_permissions::MAX_PROGRAM).collect();
            (!app.is_empty()).then_some(grant)
        })
        .collect()
}

/// The devices in `path` (none if it doesn't exist; lines that don't parse are skipped).
pub fn load(path: &Path) -> Vec<Device> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    text.lines().filter_map(parse).collect()
}

fn parse(line: &str) -> Option<Device> {
    let mut fields = line.splitn(4, '\t');
    let (hex, role, paired_at, name) = (fields.next()?, fields.next()?, fields.next()?, fields.next().unwrap_or(""));
    if hex.len() != 64 {
        return None;
    }
    let mut key = [0u8; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    let role = match role {
        "control" => Role::Control,
        "view" => Role::View,
        _ => return None,
    };
    Some(Device { key, name: name.to_string(), role, paired_at: paired_at.parse().ok()? })
}

fn line(d: &Device) -> String {
    let hex: String = d.key.iter().map(|b| format!("{b:02x}")).collect();
    let role = match d.role {
        Role::Control => "control",
        Role::View => "view",
    };
    let name: String = d.name.chars().map(|c| if c == '\t' || c == '\n' { ' ' } else { c }).collect();
    format!("{hex}\t{role}\t{}\t{name}\n", d.paired_at)
}

/// The host store port on a directory of files.
mod transfers;
pub use transfers::{TransferDir, default_base as default_transfers};

pub struct StateFiles {
    dir: PathBuf,
    transfers: Option<TransferDir>,
}

impl StateFiles {
    pub fn new(dir: PathBuf) -> StateFiles {
        StateFiles { dir, transfers: None }
    }

    /// Keeping transfers (draft 47) in `transfers` too.
    pub fn with_transfers(mut self, transfers: TransferDir) -> StateFiles {
        self.transfers = Some(transfers);
        self
    }

    fn write(&self, name: &str, lines: impl Iterator<Item = String>) -> std::io::Result<()> {
        self.write_bytes(name, lines.flat_map(String::into_bytes).collect::<Vec<u8>>().as_slice())
    }

    fn write_bytes(&self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let (path, temporary) = (self.dir.join(name), self.dir.join(format!("{name}.new")));
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(true).write(true);
        // Readable only by the user (on Windows, its profile's ACL already says so).
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)
    }
}

impl HostStore for StateFiles {
    fn store_devices(&mut self, devices: &[Device]) {
        if let Err(e) = self.write("devices", devices.iter().map(line)) {
            tracing::warn!(dir = %self.dir.display(), error = %e, "keeping the paired devices");
        }
    }

    fn store_grants(&mut self, grants: &[pw_permissions::Grant]) {
        let clean = |s: &str| s.replace(['\t', '\n', ','], " ");
        let lines = grants.iter().map(|g| {
            let apps: Vec<String> = g.scope.apps.iter().map(|a| clean(a)).collect();
            let program = g.scope.program.replace(['\t', '\n'], " ");
            format!("{}\t{}\t{}\t{program}\n", clean(&g.app_id), pw_permissions::name(g.capability), apps.join(","))
        });
        if let Err(e) = self.write("grants", lines) {
            tracing::warn!(dir = %self.dir.display(), error = %e, "keeping the capability grants");
        }
    }

    fn store_records(&mut self, theme: &pw_proto::common::Theme, settings: &pw_proto::common::AccessibilitySettings) {
        use prost::Message;
        let mut bytes = Vec::new();
        for part in [theme.encode_to_vec(), settings.encode_to_vec()] {
            bytes.extend((part.len() as u32).to_le_bytes());
            bytes.extend(part);
        }
        if let Err(e) = self.write_bytes("records", &bytes) {
            tracing::warn!(dir = %self.dir.display(), error = %e, "keeping the theme and accessibility settings");
        }
    }

    fn file_server(&self) -> Option<fn(pw_files::serve::Serve) -> pw_files::serve::Served> {
        Some(transfers::serve)
    }

    fn transfer(&mut self, op: &pw_files::Store) {
        if let Some(t) = &mut self.transfers {
            t.apply(op);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devices_round_trip_through_the_file() {
        let dir = std::env::temp_dir().join(format!("pw-device-file-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("devices");
        assert!(load(&path).is_empty(), "no file: no devices");
        assert!(load_grants(&dir.join("grants")).is_empty());
        let devices = vec![
            Device { key: [0xab; 32], name: "laptop\twith a tab".into(), role: Role::Control, paired_at: 5 },
            Device { key: [1; 32], name: "phone".into(), role: Role::View, paired_at: 9 },
        ];
        StateFiles::new(dir.clone()).store_devices(&devices);
        let back = load(&path);
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].name, "laptop with a tab");
        assert_eq!((back[1].key, back[1].role, back[1].paired_at), ([1; 32], Role::View, 9));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::write(&path, "garbage\n").unwrap();
        assert!(load(&path).is_empty(), "lines that don't parse are skipped");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
