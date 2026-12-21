//! A ready-to-paste prompt for diagnosing a broken account with Claude Code.
//! It carries paths, commands and the last log lines, never tokens or the client secret.

use crate::{conf, rc, systemd};

pub fn build(account: &str, log: &[String]) -> String {
    let unit = systemd::unit(account);
    let log = if log.is_empty() { "(brak linii logu)".to_string() } else { log.join("\n") };
    format!(
        "Zdiagnozuj konto Google Drive \"{account}\": mount rclone jako usługa systemd użytkownika jest w stanie \"błąd\".\n\
\n\
Usługa: {unit}\n\
Szablon usługi: {template}\n\
Punkt montowania: {mount}\n\
Konfiguracja rclone: {conf} (sekcja [{account}]; nie wypisuj tokenów ani client_secret)\n\
Socket sterowania rclone: {sock}\n\
\n\
Polecenia do diagnozy:\n\
  systemctl --user status {unit}\n\
  journalctl --user -u {unit} -n 100 --no-pager\n\
  mount | grep GoogleDrive/{account}\n\
\n\
Ostatnie linie logu:\n\
{log}\n\
\n\
Znajdź przyczynę (np. wygasły token invalid_grant, martwy punkt montowania, brak sieci, zła konfiguracja) i zaproponuj poprawkę. Najpierw tylko czytaj; zmiany uzgodnij ze mną.",
        template = systemd::template_dir().join("rclone-gdrive@.service").display(),
        mount = systemd::mount_dir(account).display(),
        conf = conf::conf_path().display(),
        sock = rc::socket_path(account).display(),
    )
}

pub fn prompt(account: &str) -> String {
    build(account, &systemd::log_tail(account, 15))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_names_unit_paths_and_log_but_no_secrets() {
        let p = build("praca", &["couldn't login: invalid_grant".to_string()]);
        assert!(p.contains("rclone-gdrive@praca.service"));
        assert!(p.contains("journalctl --user -u rclone-gdrive@praca.service"));
        assert!(p.contains("invalid_grant"));
        assert!(p.contains("rclone.conf") && p.contains("rclone-gdrive-praca.sock"));
        assert!(!p.contains("client_secret =") && !p.contains("access_token"));
    }
}
