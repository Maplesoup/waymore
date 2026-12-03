//! Paired devices in a file, one per line: the device's key in hex, its
//! role (`control` or `view`), when it was paired (µs on the host's clock
//! then) and its name, separated by tabs. Written whole to a temporary file
//! and renamed over the old one, readable only by the user.

use std::{
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use pw_identity::{Device, Role};
use pw_session::ports::DeviceStore;

/// Where the host keeps paired devices: `$XDG_STATE_HOME/post-wayland/devices`,
/// else `~/.local/state/post-wayland/devices`.
pub fn default_path() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local").join("state")))
        .map(|d| d.join("post-wayland").join("devices"))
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

/// The device store port on a file.
pub struct DeviceFile {
    path: PathBuf,
}

impl DeviceFile {
    pub fn new(path: PathBuf) -> DeviceFile {
        DeviceFile { path }
    }

    fn write(&self, devices: &[Device]) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temporary = self.path.with_extension("new");
        let mut file = std::fs::OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(&temporary)?;
        for d in devices {
            file.write_all(line(d).as_bytes())?;
        }
        file.sync_all()?;
        std::fs::rename(&temporary, &self.path)
    }
}

impl DeviceStore for DeviceFile {
    fn store(&mut self, devices: &[Device]) {
        if let Err(e) = self.write(devices) {
            tracing::warn!(path = %self.path.display(), error = %e, "keeping the paired devices");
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
        let devices = vec![
            Device { key: [0xab; 32], name: "laptop\twith a tab".into(), role: Role::Control, paired_at: 5 },
            Device { key: [1; 32], name: "phone".into(), role: Role::View, paired_at: 9 },
        ];
        DeviceFile::new(path.clone()).store(&devices);
        let back = load(&path);
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].name, "laptop with a tab");
        assert_eq!((back[1].key, back[1].role, back[1].paired_at), ([1; 32], Role::View, 9));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::write(&path, "garbage\n").unwrap();
        assert!(load(&path).is_empty(), "lines that don't parse are skipped");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
