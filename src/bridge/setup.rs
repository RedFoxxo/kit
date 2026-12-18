//! The secret kit and its plugin share, and `kit plugin`, which installs the plugin with it.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use aws_lc_rs::rand::{SecureRandom, SystemRandom};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use crate::config::bridge_key_file;
use crate::figma::store::private_dir;

/// Stands for the key in plugin/ui.html until `kit plugin` writes the real one.
const KEY_PLACEHOLDER: &str = "const KEY = 'KIT_BRIDGE_KEY'";

const MANIFEST: &str = include_str!("../../plugin/manifest.json");
const CODE: &str = include_str!("../../plugin/code.js");
const UI: &str = include_str!("../../plugin/ui.html");

/// Creates `path` readable by the user only (`mode 600` on Unix); fails when it exists.
fn create_private(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn read_key(file: &Path) -> io::Result<String> {
    let key = fs::read_to_string(file)?.trim().to_string();
    if key.is_empty() {
        return Err(io::Error::other(format!(
            "{} is empty; delete it, then run `kit plugin` again",
            file.display()
        )));
    }
    Ok(key)
}

/// The bridge key in `file` (~/.kit/bridge.key, readable by the user only), created on first use.
/// The plugin sends it when it connects, so a web page, which cannot read the
/// user's files, cannot pose as the plugin.
pub fn bridge_key(file: &Path) -> io::Result<String> {
    match fs::metadata(file) {
        Ok(_) => return read_key(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(dir) = file.parent() {
        private_dir(dir)?;
    }
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| io::Error::other("no random bytes for the bridge key"))?;
    let mut suffix = [0u8; 4];
    SystemRandom::new()
        .fill(&mut suffix)
        .map_err(|_| io::Error::other("no random bytes for the bridge key"))?;
    let suffix: String = suffix.iter().map(|b| format!("{b:02x}")).collect();
    let mut temp = file.as_os_str().to_owned();
    temp.push(format!(".{}.{suffix}.tmp", std::process::id()));
    let temp = Path::new(&temp);
    let linked = create_private(temp)
        .and_then(|mut f| f.write_all(URL_SAFE_NO_PAD.encode(bytes).as_bytes()))
        // A link fails when the file exists: of several kit processes starting at once, the first one's key wins, written in full.
        .and_then(|()| match fs::hard_link(temp, file) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            linked => linked,
        });
    let _ = fs::remove_file(temp);
    linked?;
    read_key(file)
}

/// What `kit plugin` does: writes the plugin to `kit_dir`/plugin with the bridge key, created
/// on first use. Answers with that folder.
pub fn install(kit_dir: &Path) -> io::Result<PathBuf> {
    let target = kit_dir.join("plugin");
    let key = bridge_key(&bridge_key_file(kit_dir))?;
    install_plugin(&target, &key)?;
    Ok(target)
}

/// Writes the Figma plugin to `target` with `key` in its window, which holds the connection.
pub fn install_plugin(target: &Path, key: &str) -> io::Result<()> {
    if !UI.contains(KEY_PLACEHOLDER) {
        return Err(io::Error::other("plugin/ui.html has no key placeholder"));
    }
    fs::create_dir_all(target)?;
    fs::write(target.join("manifest.json"), MANIFEST)?;
    fs::write(target.join("code.js"), CODE)?;
    let page = target.join("ui.html");
    let ui = UI.replacen(KEY_PLACEHOLDER, &format!("const KEY = '{key}'"), 1);
    match create_private(&page) {
        Ok(mut file) => file.write_all(ui.as_bytes())?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            // An earlier copy may have been created readable by everyone.
            #[cfg(unix)]
            fs::set_permissions(&page, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
            fs::write(&page, ui)?;
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A fresh folder under the system temp folder, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("kit-{name}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        std::os::unix::fs::PermissionsExt::mode(&fs::metadata(path).unwrap().permissions()) & 0o777
    }

    #[test]
    fn the_bridge_key_is_created_once_readable_by_the_user_only_and_shared_by_concurrent_kit_processes()
     {
        let temp = TempDir::new("key");
        let file = temp.0.join(".kit").join("bridge.key");
        let keys: Vec<String> = std::thread::scope(|s| {
            let starts: Vec<_> = (0..3)
                .map(|_| s.spawn(|| bridge_key(&file).unwrap()))
                .collect();
            starts
                .into_iter()
                .map(|start| start.join().unwrap())
                .collect()
        });
        assert!(keys.iter().all(|key| *key == keys[0]), "{keys:?}");
        assert_eq!(keys[0].len(), 43);
        assert!(
            keys[0]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert_eq!(fs::read_to_string(&file).unwrap(), keys[0]);
        #[cfg(unix)]
        {
            assert_eq!(mode(&file), 0o600);
            assert_eq!(mode(file.parent().unwrap()), 0o700);
        }
        assert_eq!(bridge_key(&file).unwrap(), keys[0]);
        // No temporary files left behind.
        assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn an_existing_key_is_read_without_its_line_end() {
        let temp = TempDir::new("key-trim");
        let file = temp.0.join("bridge.key");
        fs::write(&file, "the-key\n").unwrap();
        assert_eq!(bridge_key(&file).unwrap(), "the-key");
    }

    #[test]
    fn an_empty_key_file_says_to_delete_it_and_run_kit_plugin_again() {
        let temp = TempDir::new("key-empty");
        let file = temp.0.join("bridge.key");
        fs::write(&file, "").unwrap();
        let error = bridge_key(&file).unwrap_err().to_string();
        assert_eq!(
            error,
            format!(
                "{} is empty; delete it, then run `kit plugin` again",
                file.display()
            )
        );
    }

    #[test]
    fn kit_plugin_copies_the_plugin_with_the_key_written_into_its_window() {
        let temp = TempDir::new("plugin");
        let target = temp.0.join("plugin");
        install_plugin(&target, "the-key").unwrap();
        let ui = fs::read_to_string(target.join("ui.html")).unwrap();
        assert!(ui.contains("const KEY = 'the-key'"));
        assert!(!ui.contains(KEY_PLACEHOLDER));
        // The key proves itself in a challenge; it never goes into the address.
        assert!(!ui.contains("?key="));
        assert!(!ui.contains("npx"));
        assert!(
            fs::read_to_string(target.join("code.js"))
                .unwrap()
                .contains("const PROTOCOL")
        );
        let manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(target.join("manifest.json")).unwrap())
                .unwrap();
        assert_eq!(manifest["id"], "kit-bridge");
        #[cfg(unix)]
        assert_eq!(mode(&target.join("ui.html")), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn kit_plugin_makes_an_earlier_copy_of_the_window_private() {
        let temp = TempDir::new("plugin-again");
        let target = temp.0.join("plugin");
        fs::create_dir_all(&target).unwrap();
        let page = target.join("ui.html");
        fs::write(&page, "old, longer than the new page will be ".repeat(500)).unwrap();
        fs::set_permissions(&page, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        install_plugin(&target, "new-key").unwrap();
        assert_eq!(mode(&page), 0o600);
        let ui = fs::read_to_string(&page).unwrap();
        assert!(ui.contains("const KEY = 'new-key'") && !ui.contains("old, longer"));
    }
}
