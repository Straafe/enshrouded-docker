use super::retry;
use gsm_instance::{Instance, InstanceError};
use regex::Regex;
use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

pub fn with_manifest_recovery(
    instance: &Instance,
    label: &str,
    mut operation: impl FnMut() -> Result<(), InstanceError>,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = &instance.config;
    let steamapps = config.working_dir.join("steamapps");
    fs::create_dir_all(&steamapps)?;
    // Serialize CLI installs and updates sharing this volume, including recovery.
    let lock = File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(steamapps.join(".enshrouded-update.lock"))?;
    lock.lock()?;

    let home = PathBuf::from(env::var_os("HOME").unwrap_or_else(|| "/home/steam".into()));
    let logs: Vec<_> = [".local/share/Steam", "Steam", ".steam/steam"]
        .iter()
        .map(|dir| home.join(dir).join("logs/content_log.txt"))
        .filter_map(|path| match fs::metadata(&path) {
            Ok(metadata) => Some((path, Some(metadata))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Some((path, None)),
            Err(e) => {
                warn!(path = %path.display(), "Cannot inspect SteamCMD content log: {e}");
                None
            }
        })
        .collect();

    let failure = match retry::steamcmd(label, &mut operation) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };

    let manifest_name = format!("appmanifest_{}.acf", config.app_id);
    let manifest = steamapps.join(&manifest_name);
    let denied = Regex::new(&format!(
        r"BYldRequestDepotManifest\(\s*App:\s*{},[^)]*\):\s*Failed to get manifest request code,\s*'Access Denied'",
        config.app_id
    ))?;
    if !manifest.is_file()
        || !logs
            .iter()
            .any(|(path, before)| match new_log_text(path, before.as_ref()) {
                Ok(text) => denied.is_match(&text),
                Err(e) => {
                    warn!(path = %path.display(), "Cannot read SteamCMD content log: {e}");
                    false
                }
            })
    {
        return Err(failure.into());
    }

    warn!("SteamCMD reported depot manifest access denied after {label} failed: {failure}");
    // A new directory gives rename a fresh destination and retains earlier backups.
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let backup_dir = steamapps.join(format!("appmanifest-backup-{timestamp}"));
    fs::create_dir(&backup_dir)?;
    let backup = backup_dir.join(manifest_name);
    if let Err(error) = fs::rename(&manifest, &backup) {
        let _ = fs::remove_dir(&backup_dir);
        return Err(format!("Could not back up {}: {error}", manifest.display()).into());
    }

    warn!(backup = %backup.display(), "Backed up the app manifest. Retrying SteamCMD with validation.");
    retry::steamcmd("Manifest recovery", || instance.install()).map_err(|e| {
        format!(
            "Manifest recovery failed: {e}. Backup: {}",
            backup.display()
        )
    })?;
    let installed = Regex::new(r#"(?m)^[ \t]*"StateFlags"[ \t]+"4"[ \t]*\r?$"#)?;
    let recovered = fs::read_to_string(&manifest)
        .is_ok_and(|contents| installed.is_match(&contents))
        && config.working_dir.join(&config.command).is_file();
    if !recovered {
        return Err(format!(
            "SteamCMD did not produce a complete installation after manifest recovery. Backup: {}",
            backup.display()
        )
        .into());
    }
    info!("SteamCMD manifest recovery completed successfully.");
    Ok(())
}

/// Read entries written during the failed command, including a newly created
/// or rotated log. A denial from an earlier run must not trigger recovery.
fn new_log_text(path: &Path, before: Option<&fs::Metadata>) -> io::Result<String> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(e),
    };
    let after = file.metadata()?;
    if let Some(before) = before
        && before.dev() == after.dev()
        && before.ino() == after.ino()
        && before.len() <= after.len()
    {
        file.seek(SeekFrom::Start(before.len()))?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
