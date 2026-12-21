//! Integration tests for `install.sh` against fake `rclone`, `fusermount3`, and `systemctl`.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const FAKE_RCLONE: &str = r#"#!/bin/bash
set -eu
if [ -n "${FAKE_RCLONE_LOG:-}" ]; then
  echo "$*" >> "$FAKE_RCLONE_LOG"
fi
case "$1" in
  version)
    echo "rclone v${FAKE_RCLONE_VER:-1.69.3}"
    ;;
  config)
    case "$2" in
      file)
        echo "Configuration file is stored at:"
        if [ -n "${RCLONE_CONFIG:-}" ]; then
          echo "$RCLONE_CONFIG"
        else
          echo "${XDG_CONFIG_HOME:-$HOME/.config}/rclone/rclone.conf"
        fi
        ;;
      show)
        awk -v sec="[$3]" '
          $0 == sec { p = 1; next }
          /^\[/ { p = 0 }
          p { print }
        ' "${RCLONE_CONFIG:-${XDG_CONFIG_HOME:-$HOME/.config}/rclone/rclone.conf}"
        ;;
      update)
        ;;
      *)
        exit 1
        ;;
    esac
    ;;
  listremotes)
    sed -n 's/^\[\([^]]*\)\]$/\1:/p' "${RCLONE_CONFIG:-${XDG_CONFIG_HOME:-$HOME/.config}/rclone/rclone.conf}"
    ;;
  *)
    exit 1
    ;;
esac
"#;

const FAKE_SYSTEMCTL: &str = r#"#!/bin/bash
set -eu
echo "$*" >> "$FAKE_SYSTEMCTL_LOG"
if [ "${FAKE_SYSTEMCTL_FAIL:-}" = "$2" ]; then
  echo "Failed to connect to bus: No medium found" >&2
  exit 1
fi
if [ "$2" = "show-environment" ]; then
  if [ -n "${FAKE_RAW_ENV:-}" ]; then
    printf '%b' "$FAKE_RAW_ENV"
  else
    printf 'HOME=%s\nXDG_CONFIG_HOME=%s\nRCLONE_CONFIG=%s\n' \
      "${FAKE_SVC_HOME-$HOME}" \
      "${FAKE_SVC_XDG-$XDG_CONFIG_HOME}" \
      "${FAKE_SVC_RCLONE_CONFIG-${RCLONE_CONFIG:-}}"
  fi
elif [ "$2" = "show" ] && [ "$4" = "UnitPath" ]; then
  if [ -n "${FAKE_UNIT_PATH:-}" ]; then
    echo "$FAKE_UNIT_PATH"
  else
    # Put unit_dir first followed by a long UnitPath to stress `pipefail` + `grep -q` (SC2337).
    printf '%s' "$XDG_CONFIG_HOME/systemd/user"
    for i in $(seq 1 200); do printf ' /usr/lib/systemd/user/extra-%03d' "$i"; done
    printf '\n'
  fi
elif [ "$2" = "--no-pager" ]; then
  exit 3
fi
"#;

struct Harness {
    dir: tempfile::TempDir,
    rclone: PathBuf,
    fusermount3: PathBuf,
    conf_file: PathBuf,
    xdg_config: PathBuf,
    rclone_log: PathBuf,
    systemctl_log: PathBuf,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let rclone = bin.join("rclone");
        let fusermount3 = bin.join("fusermount3");
        let systemctl = bin.join("systemctl");
        for (p, body) in [
            (&rclone, FAKE_RCLONE),
            (&fusermount3, "#!/bin/bash\nexit 0\n"),
            (&systemctl, FAKE_SYSTEMCTL),
        ] {
            std::fs::write(p, body).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let xdg_config = dir.path().join("config");
        let conf_file = xdg_config.join("rclone/rclone.conf");
        std::fs::create_dir_all(conf_file.parent().unwrap()).unwrap();
        std::fs::write(&conf_file, "[acc]\ntype = drive\ntoken = {\"a\":1}\n").unwrap();
        std::fs::set_permissions(&conf_file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let rclone_log = dir.path().join("rclone.log");
        let systemctl_log = dir.path().join("systemctl.log");
        Self { dir, rclone, fusermount3, conf_file, xdg_config, rclone_log, systemctl_log }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new("bash");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
        c.arg(script).args(args);
        let orig_path = std::env::var("PATH").unwrap_or_default();
        c.env("PATH", format!("{}:{orig_path}", self.dir.path().join("bin").display()))
            .env("HOME", self.dir.path())
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("GDRIVE_SYNC_RCLONE", &self.rclone)
            .env("GDRIVE_SYNC_FUSERMOUNT3", &self.fusermount3)
            .env("FAKE_RCLONE_LOG", &self.rclone_log)
            .env("FAKE_SYSTEMCTL_LOG", &self.systemctl_log)
            .env_remove("RCLONE_CONFIG");
        c
    }

    fn unit_file(&self) -> PathBuf {
        self.xdg_config.join("systemd/user/rclone-gdrive@.service")
    }
}

fn combined_output(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

#[test]
fn happy_path_installs_template_marks_remote_and_enables_service() {
    let h = Harness::new();
    let out = h.cmd(&["acc"]).output().unwrap();
    let msg = combined_output(&out);
    assert!(out.status.success(), "install.sh failed: {msg}");
    assert!(h.unit_file().exists(), "unit template not installed");
    assert_eq!(std::fs::metadata(&h.conf_file).unwrap().permissions().mode() & 0o777, 0o600);
    let rlog = std::fs::read_to_string(&h.rclone_log).unwrap();
    assert!(rlog.contains("config update acc gdrive_sync true config_refresh_token=false --non-interactive"), "{rlog}");
    let slog = std::fs::read_to_string(&h.systemctl_log).unwrap();
    assert!(slog.contains("--user daemon-reload"), "{slog}");
    assert!(slog.contains("--user enable --now rclone-gdrive@acc.service"), "{slog}");
}

#[test]
fn rejects_old_rclone_version_and_missing_fusermount3() {
    let h = Harness::new();
    let out = h.cmd(&["acc"]).env("FAKE_RCLONE_VER", "1.67.9").output().unwrap();
    assert!(!out.status.success());
    assert!(combined_output(&out).contains("1.68.0"));

    let out = h.cmd(&["acc"]).env("GDRIVE_SYNC_FUSERMOUNT3", h.dir.path().join("missing")).output().unwrap();
    assert!(!out.status.success());
    assert!(combined_output(&out).contains("missing:"));
}

#[test]
fn surfaces_systemctl_show_environment_failure_and_rejects_escaped_env() {
    let h = Harness::new();
    let out = h.cmd(&["acc"]).env("FAKE_SYSTEMCTL_FAIL", "show-environment").output().unwrap();
    assert!(!out.status.success());
    let msg = combined_output(&out);
    assert!(msg.contains("Failed to connect to bus"), "show-environment failure should surface directly: {msg}");
    assert!(!msg.contains("XDG_CONFIG_HOME"), "must not misdiagnose bus failure as XDG_CONFIG_HOME: {msg}");

    let out = h.cmd(&["acc"]).env("FAKE_RAW_ENV", "RCLONE_CONFIG=$'/odd\\npath'\n").output().unwrap();
    assert!(!out.status.success());
    assert!(combined_output(&out).contains("cannot parse systemd environment entry"));
}

#[test]
fn rejects_config_mismatch_encrypted_config_and_wrong_unit_path() {
    let h = Harness::new();

    // RCLONE_CONFIG mismatch advises `import-environment RCLONE_CONFIG`.
    let custom_conf = h.dir.path().join("custom.conf");
    std::fs::copy(&h.conf_file, &custom_conf).unwrap();
    let out = h.cmd(&["acc"]).env("RCLONE_CONFIG", &custom_conf).env("FAKE_SVC_RCLONE_CONFIG", "").output().unwrap();
    assert!(!out.status.success());
    let msg = combined_output(&out);
    assert!(msg.contains("import-environment RCLONE_CONFIG"), "{msg}");

    // XDG_CONFIG_HOME mismatch (no RCLONE_CONFIG) does NOT advise `import-environment RCLONE_CONFIG`.
    let out = h.cmd(&["acc"]).env("FAKE_SVC_XDG", h.dir.path().join("other_xdg")).output().unwrap();
    assert!(!out.status.success());
    let msg = combined_output(&out);
    assert!(msg.contains("XDG_CONFIG_HOME") && !msg.contains("import-environment"), "{msg}");

    // Encrypted rclone.conf is rejected without modification.
    std::fs::write(&h.conf_file, "# Encrypted\nRCLONE_ENCRYPT_V0:\nYWJj\n").unwrap();
    let out = h.cmd(&["acc"]).output().unwrap();
    assert!(!out.status.success());
    assert!(combined_output(&out).contains("encrypted"));

    // Restore plain config and reject wrong UnitPath.
    std::fs::write(&h.conf_file, "[acc]\ntype = drive\ntoken = {\"a\":1}\n").unwrap();
    let out = h.cmd(&["acc"]).env("FAKE_UNIT_PATH", "/elsewhere/systemd/user /etc/systemd/user").output().unwrap();
    assert!(!out.status.success());
    assert!(combined_output(&out).contains("systemd does not look for units"));
}

#[test]
fn upgrades_old_template_with_non_destructive_backups_and_preserves_symlinks() {
    let h = Harness::new();
    let unit = h.unit_file();
    let bak = unit.with_extension("service.bak");
    let bak1 = h.xdg_config.join("systemd/user/rclone-gdrive@.service.bak.1");
    std::fs::create_dir_all(unit.parent().unwrap()).unwrap();

    // Old version -> replaced, backup created at .bak.
    std::fs::write(&unit, "[Unit]\nX-GdriveSync-Version=0.0.1\n# old1\n").unwrap();
    let out = h.cmd(&["acc"]).output().unwrap();
    assert!(out.status.success(), "{}", combined_output(&out));
    assert!(std::fs::read_to_string(&bak).unwrap().contains("# old1"));
    assert_eq!(std::fs::read_to_string(&unit).unwrap(), gdrive_sync::systemd::UNIT_TEMPLATE);

    // Second upgrade -> keeps .bak intact, writes .bak.1.
    std::fs::write(&unit, "no version header\n").unwrap();
    let out = h.cmd(&["acc"]).output().unwrap();
    assert!(out.status.success(), "{}", combined_output(&out));
    assert!(std::fs::read_to_string(&bak).unwrap().contains("# old1"));
    assert_eq!(std::fs::read_to_string(&bak1).unwrap(), "no version header\n");

    // Newer version (from a newer build) -> left alone, no new backup.
    let newer = "[Unit]\nX-GdriveSync-Version=999.0.0\n# newer\n";
    std::fs::write(&unit, newer).unwrap();
    let out = h.cmd(&["acc"]).output().unwrap();
    assert!(out.status.success(), "{}", combined_output(&out));
    assert_eq!(std::fs::read_to_string(&unit).unwrap(), newer);
    assert!(!h.xdg_config.join("systemd/user/rclone-gdrive@.service.bak.2").exists());

    // Symlink -> left untouched even if pointing to an older version.
    std::fs::remove_file(&unit).unwrap();
    let target = h.dir.path().join("custom.service");
    std::fs::write(&target, "[Unit]\nX-GdriveSync-Version=0.0.1\n").unwrap();
    std::os::unix::fs::symlink(&target, &unit).unwrap();
    let out = h.cmd(&["acc"]).output().unwrap();
    assert!(out.status.success(), "{}", combined_output(&out));
    assert!(unit.symlink_metadata().unwrap().file_type().is_symlink());
    assert!(std::fs::read_to_string(&target).unwrap().contains("0.0.1"));
}
