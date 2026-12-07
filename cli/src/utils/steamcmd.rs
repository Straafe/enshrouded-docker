use super::retry;
use gsm_instance::steamcmd::steamcmd_command;
use gsm_instance::{Instance, InstanceConfig, InstanceError};
use regex::Regex;
use std::env;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, info, warn};

const BACKUP_PREFIX: &str = "appmanifest-backup-";
const BACKUPS_KEPT: usize = 5;

/// Why an install or update did not complete.
#[derive(Debug)]
pub struct Failure {
    message: String,
    /// The app manifest was moved aside and the reinstall that should have
    /// replaced it did not complete, so the install is in an unknown state.
    pub recovery_failed: bool,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

fn failed(message: impl fmt::Display) -> Failure {
    Failure {
        message: message.to_string(),
        recovery_failed: false,
    }
}

fn recovery_failed(message: String) -> Failure {
    Failure {
        message,
        recovery_failed: true,
    }
}

/// Run a SteamCMD install or update. If it fails because Steam refused the
/// previously installed depot manifest, move the app manifest aside and
/// reinstall, which makes SteamCMD validate the files instead of diffing
/// against a manifest it is no longer allowed to download.
pub fn with_manifest_recovery(
    instance: &Instance,
    label: &str,
    mut operation: impl FnMut() -> Result<(), InstanceError>,
) -> Result<(), Failure> {
    let config = &instance.config;
    let steamapps = config.working_dir.join("steamapps");
    let _lock = lock_updates(&steamapps);

    let logs: Vec<_> = steam_roots()
        .into_iter()
        .map(|root| root.join("logs/content_log.txt"))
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

    let manifest_name = manifest_name(config);
    let manifest = steamapps.join(&manifest_name);
    if !manifest.is_file() {
        return Err(failed(failure));
    }
    let denied = Regex::new(&format!(
        r"BYldRequestDepotManifest\(\s*App:\s*{},[^)]*\):\s*Failed to get manifest request code,\s*'Access Denied'",
        config.app_id
    ))
    .map_err(failed)?;
    let mut inspected = Vec::new();
    let mut found = false;
    for (path, before) in &logs {
        match new_log_text(path, before.as_ref()) {
            Ok(Some(text)) => {
                inspected.push(path.display().to_string());
                found |= denied.is_match(&text);
            }
            Ok(None) => {}
            Err(e) => warn!(path = %path.display(), "Cannot read SteamCMD content log: {e}"),
        }
    }
    if !found {
        if inspected.is_empty() {
            warn!(
                "No SteamCMD content log found, so {label} could not be checked for a depot manifest denial. Looked for: {}",
                logs.iter()
                    .map(|(path, _)| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        } else {
            info!(
                "No depot manifest denial in {}; not attempting manifest recovery.",
                inspected.join(", ")
            );
        }
        return Err(failed(failure));
    }

    warn!("SteamCMD reported depot manifest access denied after {label} failed: {failure}");
    // A new directory gives rename a fresh destination and retains earlier backups.
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(failed)?
        .as_nanos();
    let backup_dir = steamapps.join(format!("{BACKUP_PREFIX}{timestamp}"));
    fs::create_dir(&backup_dir)
        .map_err(|e| failed(format!("Could not create {}: {e}", backup_dir.display())))?;
    let backup = backup_dir.join(manifest_name);
    if let Err(error) = fs::rename(&manifest, &backup) {
        let _ = fs::remove_dir(&backup_dir);
        return Err(failed(format!(
            "Could not back up {}: {error}",
            manifest.display()
        )));
    }
    prune_backups(&steamapps);

    warn!(backup = %backup.display(), "Backed up the app manifest. Retrying SteamCMD with validation.");
    retry::steamcmd("Manifest recovery", || instance.install()).map_err(|e| {
        recovery_failed(format!(
            "Manifest recovery failed: {e}. Backup: {}",
            backup.display()
        ))
    })?;
    let installed = Regex::new(r#"(?m)^[ \t]*"StateFlags"[ \t]+"4"[ \t]*\r?$"#).map_err(failed)?;
    let recovered = fs::read_to_string(&manifest)
        .is_ok_and(|contents| installed.is_match(&contents))
        && config.working_dir.join(&config.command).is_file();
    if !recovered {
        return Err(recovery_failed(format!(
            "SteamCMD did not produce a complete installation after manifest recovery. Backup: {}",
            backup.display()
        )));
    }
    info!("SteamCMD manifest recovery completed successfully.");
    Ok(())
}

/// Whether the installed server is behind the build Steam currently serves.
///
/// The installed build comes from the app manifest and the current one from
/// asking Steam through SteamCMD. A missing manifest, or one with no build in
/// it, counts as needing an update: that is the state a failed manifest
/// recovery leaves behind, and a reinstall is what repairs it. If Steam cannot
/// be asked, the answer is "no", so a running server is never stopped on a
/// guess.
pub fn update_needed(config: &InstanceConfig) -> bool {
    let steamapps = config.working_dir.join("steamapps");
    let manifest = steamapps.join(manifest_name(config));
    let contents = match fs::read_to_string(&manifest) {
        Ok(contents) => contents,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            warn!(
                "{} is missing; the server needs installing.",
                manifest.display()
            );
            return true;
        }
        Err(e) => {
            warn!(
                "Cannot read {} ({e}); skipping the update check.",
                manifest.display()
            );
            return false;
        }
    };
    let Some(installed) = manifest_value(&contents, "buildid") else {
        warn!(
            "{} records no build; the server needs installing.",
            manifest.display()
        );
        return true;
    };
    let branch = manifest_value(&contents, "BetaKey")
        .filter(|branch| !branch.is_empty())
        .unwrap_or_else(|| "public".to_owned());

    let _lock = lock_updates(&steamapps);
    let latest = retry::steamcmd("Update check", || {
        clear_app_info_cache();
        latest_build(steamcmd_command(), config.app_id, &branch)
    });
    match latest {
        Ok(latest) => {
            info!("Installed build {installed}; latest build on '{branch}' is {latest}.");
            latest != installed
        }
        Err(e) => {
            warn!("Could not check Steam for updates: {e}");
            false
        }
    }
}

/// Ask Steam, through SteamCMD, for the build a branch currently serves.
fn latest_build(mut steamcmd: Command, app_id: u32, branch: &str) -> Result<String, String> {
    let output = steamcmd
        .args(["+login", "anonymous", "+app_info_update", "1"])
        .args(["+app_info_print", &app_id.to_string(), "+quit"])
        .output()
        .map_err(|e| format!("could not run SteamCMD: {e}"))?;
    let text = String::from_utf8_lossy(&output.stdout);
    branch_build(&text, app_id, branch).ok_or_else(|| {
        format!(
            "SteamCMD ({}) reported no build for branch '{branch}' of app {app_id}",
            output.status
        )
    })
}

/// SteamCMD answers `app_info_print` from its cache when it has one, and the
/// cache is only as fresh as the last SteamCMD run, which in a long-lived
/// container is the last update. Removing it forces a fetch from Steam.
fn clear_app_info_cache() {
    for root in steam_roots() {
        let cache = root.join("appcache/appinfo.vdf");
        match fs::remove_file(&cache) {
            Ok(()) => debug!("Removed {}", cache.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => warn!("Could not remove {}: {e}", cache.display()),
        }
    }
}

/// Find `depots.branches.<branch>.buildid` in `app_info_print` output.
///
/// The output is SteamCMD's banner followed by the app's info as text VDF:
/// quoted strings, where a key is followed by either a value or a `{}` block.
fn branch_build(output: &str, app_id: u32, branch: &str) -> Option<String> {
    #[derive(PartialEq)]
    enum Token {
        Open,
        Close,
        Text(String),
    }

    let mut tokens = Vec::new();
    let mut chars = output.chars();
    while let Some(c) = chars.next() {
        match c {
            '{' => tokens.push(Token::Open),
            '}' => tokens.push(Token::Close),
            '"' => {
                let mut text = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => text.extend(chars.next()),
                        c => text.push(c),
                    }
                }
                tokens.push(Token::Text(text));
            }
            _ => {}
        }
    }

    let root = app_id.to_string();
    let start = tokens
        .windows(2)
        .position(|pair| pair[0] == Token::Text(root.clone()) && pair[1] == Token::Open)?;
    let mut path: Vec<&str> = Vec::new();
    let mut at = start;
    while at < tokens.len() {
        match (&tokens[at], tokens.get(at + 1)) {
            (Token::Text(key), Some(Token::Open)) => {
                path.push(key);
                at += 2;
            }
            (Token::Text(key), Some(Token::Text(value))) => {
                let in_branch = matches!(path[..], [_, depots, branches, name]
                    if depots.eq_ignore_ascii_case("depots")
                        && branches.eq_ignore_ascii_case("branches")
                        && name == branch);
                if in_branch
                    && key.eq_ignore_ascii_case("buildid")
                    && !value.is_empty()
                    && value.bytes().all(|b| b.is_ascii_digit())
                {
                    return Some(value.clone());
                }
                at += 2;
            }
            (Token::Close, _) => {
                path.pop();
                if path.is_empty() {
                    return None;
                }
                at += 1;
            }
            _ => at += 1,
        }
    }
    None
}

/// The first value recorded for `key` in an app manifest.
fn manifest_value(manifest: &str, key: &str) -> Option<String> {
    let pattern = format!(r#"(?mi)^[ \t]*"{}"[ \t]+"([^"]*)""#, regex::escape(key));
    Some(Regex::new(&pattern).ok()?.captures(manifest)?[1].to_owned())
}

fn manifest_name(config: &InstanceConfig) -> String {
    format!("appmanifest_{}.acf", config.app_id)
}

/// Where SteamCMD may keep its own logs and caches, depending on how it was
/// installed and which of `~/.steam`'s links exist.
fn steam_roots() -> Vec<PathBuf> {
    let home = PathBuf::from(env::var_os("HOME").unwrap_or_else(|| "/home/steam".into()));
    [".local/share/Steam", "Steam", ".steam/steam"]
        .iter()
        .map(|dir| home.join(dir))
        .collect()
}

/// Serialize SteamCMD runs that share this volume, including recovery.
///
/// Some volumes (certain network mounts) cannot take a lock. That only loses
/// the protection against two runs overlapping, so it is not a reason to
/// refuse to install or update.
fn lock_updates(steamapps: &Path) -> Option<File> {
    let path = steamapps.join(".enshrouded-update.lock");
    let lock = || -> io::Result<File> {
        fs::create_dir_all(steamapps)?;
        let file = File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)?;
        file.lock()?;
        Ok(file)
    };
    match lock() {
        Ok(file) => Some(file),
        Err(e) => {
            warn!(
                "Could not lock {} ({e}); continuing without it.",
                path.display()
            );
            None
        }
    }
}

/// Keep the newest manifest backups and delete the rest, oldest first.
fn prune_backups(steamapps: &Path) {
    let entries = match fs::read_dir(steamapps) {
        Ok(entries) => entries,
        Err(e) => {
            warn!(
                "Could not list {} to prune manifest backups: {e}",
                steamapps.display()
            );
            return;
        }
    };
    // Only real directories this module named: `file_type` does not follow links.
    let mut backups: Vec<(u128, PathBuf)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            if !entry.file_type().ok()?.is_dir() {
                return None;
            }
            let name = entry.file_name();
            let timestamp = name.to_str()?.strip_prefix(BACKUP_PREFIX)?;
            if !timestamp.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((timestamp.parse().ok()?, entry.path()))
        })
        .collect();
    backups.sort();
    let excess = backups.len().saturating_sub(BACKUPS_KEPT);
    for (_, dir) in backups.into_iter().take(excess) {
        match fs::remove_dir_all(&dir) {
            Ok(()) => info!("Removed old manifest backup {}", dir.display()),
            Err(e) => warn!(
                "Could not remove old manifest backup {}: {e}",
                dir.display()
            ),
        }
    }
}

/// Read entries written during the failed command, including a newly created
/// or rotated log. A denial from an earlier run must not trigger recovery.
/// `None` means there is no log at this path.
fn new_log_text(path: &Path, before: Option<&fs::Metadata>) -> io::Result<Option<String>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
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
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const APP_INFO: &str = r#"Redirecting stderr to '/home/steam/.steam/steam/logs/stderr.txt'
[  0%] Checking for available updates...
Steam Console Client (c) Valve Corporation - version 1794537082
-- type 'quit' to exit --
Loading Steam API...OK

Connecting anonymously to Steam Public...OK
Waiting for client config...OK
Waiting for user info...OK
AppID : 2278520, change number : 26123456/0, last change : Sat Dec  5 10:00:00 2026
"2278520"
{
	"common"
	{
		"name"		"Enshrouded Dedicated Server"
		"buildid"		"1"
	}
	"depots"
	{
		"2278521"
		{
			"manifests"
			{
				"public"
				{
					"gid"		"1217049223522564718"
					"buildid"		"2"
				}
			}
		}
		"branches"
		{
			"public"
			{
				"buildid"		"20937458"
				"timeupdated"		"1796400000"
			}
			"experimental"
			{
				"buildid"		"21000001"
				"description"		"a \"quoted\" {note}"
			}
		}
	}
}
"#;

    #[test]
    fn reads_each_branch_build_and_ignores_same_named_keys_elsewhere() {
        assert_eq!(
            branch_build(APP_INFO, 2278520, "public").as_deref(),
            Some("20937458")
        );
        assert_eq!(
            branch_build(APP_INFO, 2278520, "experimental").as_deref(),
            Some("21000001")
        );
    }

    #[test]
    fn reports_nothing_without_the_app_or_branch() {
        assert_eq!(branch_build(APP_INFO, 2278520, "missing"), None);
        assert_eq!(branch_build(APP_INFO, 227852, "public"), None);
        assert_eq!(
            branch_build(
                "No app info for AppID 2278520 found, requesting...\n",
                2278520,
                "public"
            ),
            None
        );
        // Cut off before the branches block, as when SteamCMD exits early.
        let truncated = &APP_INFO[..APP_INFO.find("\"branches\"").unwrap()];
        assert_eq!(branch_build(truncated, 2278520, "public"), None);
    }

    #[test]
    fn reads_manifest_values() {
        let manifest = "\"AppState\"\n{\n\t\"appid\"\t\t\"2278520\"\n\t\"buildid\"\t\t\"20937458\"\n\t\"UserConfig\"\n\t{\n\t\t\"BetaKey\"\t\t\"experimental\"\n\t}\n}\n";
        assert_eq!(
            manifest_value(manifest, "buildid").as_deref(),
            Some("20937458")
        );
        assert_eq!(
            manifest_value(manifest, "BetaKey").as_deref(),
            Some("experimental")
        );
        assert_eq!(manifest_value(manifest, "TargetBuildID"), None);
    }

    #[test]
    fn asks_steamcmd_for_fresh_app_info() {
        let dir = tempdir().unwrap();
        let script = dir.path().join("steamcmd");
        let args = dir.path().join("args");
        fs::write(
            &script,
            format!(
                "printf '%s\\n' \"$@\" > '{}'\ncat <<'EOF'\n{APP_INFO}EOF\n",
                args.display()
            ),
        )
        .unwrap();
        // Run through `sh` rather than executing a file this process just wrote.
        let mut steamcmd = Command::new("sh");
        steamcmd.arg(&script);

        assert_eq!(
            latest_build(steamcmd, 2278520, "public").as_deref(),
            Ok("20937458")
        );
        assert_eq!(
            fs::read_to_string(&args).unwrap(),
            "+login\nanonymous\n+app_info_update\n1\n+app_info_print\n2278520\n+quit\n"
        );
    }

    #[test]
    fn reports_a_steamcmd_run_that_prints_no_build() {
        let mut steamcmd = Command::new("sh");
        steamcmd.args(["-c", "exit 5"]);
        let error = latest_build(steamcmd, 2278520, "public").unwrap_err();
        assert!(error.contains("no build for branch 'public'"), "{error}");
    }

    #[test]
    fn prunes_only_the_oldest_backups_it_named() {
        let steamapps = tempdir().unwrap();
        let dir = |name: &str| steamapps.path().join(name);
        for timestamp in [3, 10, 1, 7, 5, 2, 20] {
            let backup = dir(&format!("{BACKUP_PREFIX}{timestamp}"));
            fs::create_dir(&backup).unwrap();
            fs::write(backup.join("appmanifest_2278520.acf"), "manifest").unwrap();
        }
        // Not ours to delete: wrong name, a file, and a link to a directory.
        fs::create_dir(dir("appmanifest-backup-old")).unwrap();
        fs::create_dir(dir("common")).unwrap();
        fs::write(dir("appmanifest-backup-0"), "a file").unwrap();
        std::os::unix::fs::symlink(dir("common"), dir("appmanifest-backup-4")).unwrap();

        prune_backups(steamapps.path());

        let mut left: Vec<_> = fs::read_dir(steamapps.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "appmanifest-backup-0",
                "appmanifest-backup-10",
                "appmanifest-backup-20",
                "appmanifest-backup-3",
                "appmanifest-backup-4",
                "appmanifest-backup-5",
                "appmanifest-backup-7",
                "appmanifest-backup-old",
                "common",
            ]
        );
    }
}
