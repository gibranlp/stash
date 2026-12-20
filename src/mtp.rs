use std::path::PathBuf;
use std::process::Command;

pub struct Phone {
    pub name: String,
    pub uri: String,
}

fn parse_phones(listing: &str) -> Vec<Phone> {
    let mut phones = Vec::new();
    let mut volume_name = None;
    for line in listing.lines().map(str::trim) {
        if let Some((kind, name)) = line.split_once("): ") {
            if kind.starts_with("Volume(") {
                volume_name = Some(name);
            } else if kind.starts_with("Drive(") || kind.starts_with("Mount(") {
                volume_name = None;
            }
        }
        if let Some(uri) = line.strip_prefix("activation_root=mtp://")
            && let Some(name) = volume_name.take()
        {
            phones.push(Phone {
                name: name.to_owned(),
                uri: format!("mtp://{uri}"),
            });
        }
    }
    phones
}

pub fn discover() -> Vec<Phone> {
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    // The MTP volume monitor also reports devices that have no active mount.
    Command::new("gio")
        .args(["mount", "-li"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| parse_phones(&String::from_utf8_lossy(&output.stdout)))
        .unwrap_or_default()
}

pub fn mount_dir() -> PathBuf {
    #[cfg(target_os = "linux")]
    {
        let uid = unsafe { libc::geteuid() };
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("/run/user/{uid}")))
            .join("gvfs")
    }
    #[cfg(not(target_os = "linux"))]
    PathBuf::new()
}

pub fn mounted_paths() -> Vec<PathBuf> {
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    let mut paths = std::fs::read_dir(mount_dir())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("mtp:") || name.starts_with("gphoto2:")
        })
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    paths.sort();
    paths
}

pub fn mounted_phone(uri: &str) -> Option<PathBuf> {
    let host = uri.strip_prefix("mtp://")?.split('/').next()?;
    let host = urlencoding::decode(host).ok()?;
    mounted_paths().into_iter().find(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("mtp:host="))
            .and_then(|encoded| urlencoding::decode(encoded).ok())
            .is_some_and(|mounted_host| mounted_host == host)
    })
}

pub fn mount_phone(uri: &str) -> Result<PathBuf, String> {
    if let Some(path) = mounted_phone(uri) {
        return Ok(path);
    }
    let output = Command::new("gio")
        .args(["mount", uri])
        .output()
        .map_err(|error| format!("Could not run gio: {error}"))?;
    if !output.status.success() {
        return mounted_phone(uri).ok_or_else(|| {
            let stderr = String::from_utf8_lossy(&output.stderr);
            format!(
                "Could not mount phone: {}",
                stderr.lines().last().unwrap_or("gio mount failed")
            )
        });
    }
    // The desktop mount can become visible in FUSE shortly after GIO returns.
    for _ in 0..10 {
        if let Some(path) = mounted_phone(uri) {
            return Ok(path);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Err("Phone mounted, but GVfs storage is unavailable. Check gvfs-fuse.".to_owned())
}

#[cfg(target_os = "linux")]
pub fn destination_uri(path: &std::path::Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    let root = mount_dir();
    let mut components = path.strip_prefix(root).ok()?.components();
    let Component::Normal(mount) = components.next()? else {
        return None;
    };
    let host = mount.to_str()?.strip_prefix("mtp:host=")?;
    let host = urlencoding::decode(host).ok()?;
    let host = if host.starts_with("[usb:") && host.ends_with(']') {
        host
    } else {
        urlencoding::encode(&host).into_owned().into()
    };
    let mut uri = format!("mtp://{host}");
    let root_len = uri.len();
    for component in components {
        let Component::Normal(name) = component else {
            return None;
        };
        uri.push('/');
        uri.push_str(&urlencoding::encode_binary(name.as_bytes()));
    }
    (uri.len() > root_len).then_some(uri)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn maps_only_mtp_destinations_to_encoded_gio_uris() {
        let root = mount_dir();
        assert_eq!(
            destination_uri(&root.join("mtp:host=Xiaomi/Internal shared storage/Music/A #1%.mp3")),
            Some("mtp://Xiaomi/Internal%20shared%20storage/Music/A%20%231%25.mp3".to_owned()),
        );
        assert_eq!(
            destination_uri(&root.join("mtp:host=%5Busb%3A001%2C008%5D/Storage/song.mp3")),
            Some("mtp://[usb:001,008]/Storage/song.mp3".to_owned()),
        );
        assert_eq!(
            destination_uri(&root.join("gphoto2:host=camera/Storage/song.mp3")),
            None
        );
    }

    #[test]
    fn discovers_mtp_volumes_with_and_without_mounts() {
        let phones = parse_phones(
            r#"
Drive(0): Disk
  Volume(0): Backups
    activation_root=file:///media/backups
Volume(0): Xiaomi 13 Ultra
  activation_root=mtp://Xiaomi_Xiaomi_13_Ultra_df793653/
  Mount(0): Xiaomi 13 Ultra -> mtp://Xiaomi_Xiaomi_13_Ultra_df793653/
Volume(1): Other Phone
  activation_root=mtp://Other_Phone/
Mount(1): mtp -> mtp://Xiaomi_Xiaomi_13_Ultra_df793653/
"#,
        );
        assert_eq!(
            phones
                .iter()
                .map(|phone| phone.name.as_str())
                .collect::<Vec<_>>(),
            ["Xiaomi 13 Ultra", "Other Phone"]
        );
        assert_eq!(phones[1].uri, "mtp://Other_Phone/");
    }
}
