use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

use tempfile::TempDir;

const DENIED: &str = "[2026-11-13 20:00:00] CDepotDownloadMgr::BYldRequestDepotManifest( App: 2278520, Depot: 2278521, Manifest: 1217049223522564718, branch: ): Failed to get manifest request code, 'Access Denied'";
const INSTALLED: &str = "\"AppState\"\n{\n\t\"StateFlags\"\t\t\"4\"\n}\n";

struct TestInstall {
    root: TempDir,
    server: PathBuf,
    log: PathBuf,
    manifest: PathBuf,
}

impl TestInstall {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let server = root.path().join("server");
        let steamapps = server.join("steamapps");
        let log_dir = root.path().join(".local/share/Steam/logs");
        fs::create_dir_all(&steamapps).unwrap();
        fs::create_dir_all(&log_dir).unwrap();
        let manifest = steamapps.join("appmanifest_2278520.acf");
        fs::write(&manifest, "previous manifest").unwrap();
        fs::write(server.join("enshrouded_server.exe"), "game binary").unwrap();
        let log = log_dir.join("content_log.txt");
        Self {
            root,
            server,
            log,
            manifest,
        }
    }

    fn run(&self, denial: &str, recovery_flags: &str) -> Output {
        let fake = self.root.path().join("steamcmd");
        fs::write(
            &fake,
            r#"#!/bin/sh
set -eu
case " $* " in
  *" +app_update 2278520 validate "*) ;;
  *) exit 2 ;;
esac
if [ -f "$MANIFEST" ]; then
    [ -z "$DENIAL" ] || printf '%s\n' "$DENIAL" >> "$CONTENT_LOG"
    exit 8
fi
printf '"AppState"\n{\n\t"StateFlags"\t\t"%s"\n}\n' "$RECOVERY_FLAGS" > "$MANIFEST"
"#,
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

        Command::new(env!("CARGO_BIN_EXE_enshrouded"))
            .args(["install", "--path"])
            .arg(&self.server)
            .env("HOME", self.root.path())
            .env("STEAMCMD_PATH", fake)
            .env("STEAMCMD_ATTEMPTS", "1")
            .env("MANIFEST", &self.manifest)
            .env("CONTENT_LOG", &self.log)
            .env("DENIAL", denial)
            .env("RECOVERY_FLAGS", recovery_flags)
            .output()
            .unwrap()
    }

    fn backups(&self) -> Vec<String> {
        fs::read_dir(self.manifest.parent().unwrap())
            .unwrap()
            .map(|item| item.unwrap().path())
            .filter(|path| path.is_dir())
            .map(|dir| fs::read_to_string(dir.join(self.manifest.file_name().unwrap())).unwrap())
            .collect()
    }
}

#[test]
fn fresh_denial_recovers_and_preserves_each_previous_manifest() {
    let install = TestInstall::new();
    for _ in 0..2 {
        let output = install.run(DENIED, "4");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(fs::read_to_string(&install.manifest).unwrap(), INSTALLED);
    }
    let mut backups = install.backups();
    backups.sort();
    assert_eq!(backups, [INSTALLED, "previous manifest"]);
}

#[test]
fn stale_or_unrelated_denial_leaves_manifest_in_place() {
    let install = TestInstall::new();
    fs::write(&install.log, format!("{DENIED}\n")).unwrap();
    for denial in ["".to_owned(), DENIED.replace("2278520", "22785200")] {
        assert!(!install.run(&denial, "4").status.success());
        assert_eq!(
            fs::read_to_string(&install.manifest).unwrap(),
            "previous manifest"
        );
        assert!(install.backups().is_empty());
    }
}

#[test]
fn incomplete_recovery_exits_unsuccessfully_even_if_steamcmd_exits_zero() {
    let install = TestInstall::new();
    let output = install.run(DENIED, "6");
    assert!(!output.status.success());
    assert_eq!(install.backups(), ["previous manifest"]);
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("did not produce a complete installation")
    );
}
