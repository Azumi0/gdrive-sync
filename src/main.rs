use gdrive_sync::collect::{Account, Collector, Health as Sys, human_size};
use gdrive_sync::rc::Kind;
use gdrive_sync::{actions, conf, diag, systemd};
use slint::{ComponentHandle, Model, VecModel};
use std::cell::RefCell;
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

slint::include_modules!();

thread_local! {
    // UI-thread only; the poller thread reaches them through upgrade_in_event_loop.
    static MODELS: RefCell<Option<(Rc<VecModel<AccountRow>>, Rc<VecModel<TransferRow>>)>> = const { RefCell::new(None) };
    // Pending uploads per account from the latest poll, only to show a number in the remove dialog.
    static QUEUES: RefCell<Vec<(String, usize)>> = const { RefCell::new(Vec::new()) };
}

/// Update a list model row by row. `set_vec` would rebuild every row, and a rebuilt row loses its
/// hover state (and restarts its tooltip), which happened on every poll.
fn sync<T: Clone + PartialEq + 'static>(m: &VecModel<T>, new: Vec<T>) {
    for (i, row) in new.iter().enumerate() {
        if i < m.row_count() {
            if m.row_data(i).as_ref() != Some(row) {
                m.set_row_data(i, row.clone());
            }
        } else {
            m.push(row.clone());
        }
    }
    while m.row_count() > new.len() {
        m.remove(m.row_count() - 1);
    }
}

fn pending(a: &Account) -> usize {
    a.transfers.iter().filter(|t| t.kind != Kind::Downloading).count()
}

fn apply(ui: &AppWindow, accounts: Vec<Account>) {
    let st = ui.global::<AppState>();
    let rows: Vec<AccountRow> = accounts
        .iter()
        .map(|a| AccountRow {
            name: a.name.as_str().into(),
            email: a.email.as_str().into(),
            path: format!("~/GoogleDrive/{}", a.name).into(),
            health: match a.health {
                Sys::Running => Health::Running,
                Sys::Starting => Health::Starting,
                Sys::Stopped => Health::Stopped,
                Sys::Failed => Health::Failed,
            },
            detail: a.detail.as_str().into(),
            queued: pending(a) as i32,
        })
        .collect();
    let mut transfers: Vec<(u8, TransferRow)> = Vec::new();
    for a in &accounts {
        for t in &a.transfers {
            let frac = if t.size > 0 { (t.bytes as f32 / t.size as f32).clamp(0.0, 1.0) } else { 0.0 };
            let (order, kind, progress, detail) = match t.kind {
                Kind::Uploading => (0, TransferKind::Uploading, frac, format!("{:.0}%", frac * 100.0)),
                Kind::Queued => (1, TransferKind::Queued, -1.0, format!("za {} s", t.starts_in.unwrap_or(0))),
                Kind::Downloading => (2, TransferKind::Downloading, frac, format!("{:.0}%", frac * 100.0)),
            };
            transfers.push((
                order,
                TransferRow { account: a.name.as_str().into(), name: t.name.as_str().into(), size: human_size(t.size).into(), kind, progress, detail: detail.into() },
            ));
        }
    }
    transfers.sort_by_key(|(o, _)| *o);
    st.set_summary_queued(accounts.iter().map(pending).sum::<usize>().to_string().into());
    QUEUES.with(|q| *q.borrow_mut() = accounts.iter().map(|a| (a.name.clone(), pending(a))).collect());
    MODELS.with(|m| {
        if let Some((am, tm)) = m.borrow().as_ref() {
            sync(am, rows);
            sync(tm, transfers.into_iter().map(|(_, r)| r).collect());
        }
    });
}

fn stop_in_background(w: &slint::Weak<AppWindow>, name: String) {
    let w = w.clone();
    std::thread::spawn(move || {
        if let Err(e) = systemd::disable_now(&name) {
            show_message(&w, "Nie udało się zatrzymać usługi", e);
        }
    });
}

fn xdg_open(arg: &str) {
    if let Ok(mut child) = Command::new("xdg-open").arg(arg).spawn() {
        std::thread::spawn(move || drop(child.wait())); // reap it, or it stays a zombie until we exit
    }
}

fn show_message(ui: &slint::Weak<AppWindow>, title: &str, text: String) {
    let title = title.to_string();
    let _ = ui.upgrade_in_event_loop(move |ui| {
        let st = ui.global::<AppState>();
        st.set_message_title(title.into());
        st.set_message_text(text.into());
        st.set_message_visible(true);
    });
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;
    let accounts_model = Rc::new(VecModel::<AccountRow>::default());
    let transfers_model = Rc::new(VecModel::<TransferRow>::default());
    let st = ui.global::<AppState>();
    st.set_accounts(accounts_model.clone().into());
    st.set_transfers(transfers_model.clone().into());
    st.set_summary_queued("0".into());
    st.set_app_name(env!("CARGO_PKG_NAME").into());
    st.set_app_version(systemd::APP_VERSION.into());
    st.set_app_repo(env!("CARGO_PKG_REPOSITORY").into());
    {
        let w = ui.as_weak();
        st.on_info_open(move || {
            let ui = w.upgrade().unwrap();
            let st = ui.global::<AppState>();
            st.set_unit_version(
                match systemd::installed_version() {
                    None => "jeszcze nie zainstalowany (instaluje się przy dodaniu pierwszego konta)".to_string(),
                    Some(Some(v)) if v == systemd::APP_VERSION => format!("{v} (aktualny)"),
                    Some(Some(v)) => format!("{v} (inny niż aplikacja; zostanie podmieniony przy następnym dodaniu lub uruchomieniu konta, stara kopia trafi do .bak)"),
                    Some(None) => "bez numeru wersji (zostanie podmieniony przy następnym dodaniu lub uruchomieniu konta, stara kopia trafi do .bak)".to_string(),
                }
                .into(),
            );
            st.set_info_visible(true);
        });
    }
    MODELS.with(|m| *m.borrow_mut() = Some((accounts_model, transfers_model)));

    let cancel = Arc::new(AtomicBool::new(false));
    let login_running = Arc::new(AtomicBool::new(false));

    // --- add / re-login -------------------------------------------------------------
    {
        let w = ui.as_weak();
        st.on_add_open(move || {
            let ui = w.upgrade().unwrap();
            let st = ui.global::<AppState>();
            let (id, secret) = conf::existing_client(&conf::read()).unwrap_or_default();
            st.set_add_title("Dodaj konto Google".into());
            st.set_add_name("".into());
            st.set_add_name_locked(false);
            st.set_add_client_id(id.into());
            st.set_add_client_secret(secret.into());
            st.set_add_error("".into());
            st.set_add_busy(false);
            st.set_add_visible(true);
        });
    }
    {
        let w = ui.as_weak();
        let (cancel, login_running) = (cancel.clone(), login_running.clone());
        st.on_add_submit(move || {
            let ui = w.upgrade().unwrap();
            let st = ui.global::<AppState>();
            let name = st.get_add_name().to_string();
            let locked = st.get_add_name_locked();
            let (id, secret) = (st.get_add_client_id().to_string(), st.get_add_client_secret().to_string());
            let text = conf::read();
            let err = if !conf::valid_name(&name) {
                Some("Nazwa: 1–32 znaków, zaczyna się od litery lub cyfry, dalej litery, cyfry, _ lub -.")
            } else if !locked && conf::exists(&text, &name) {
                Some("Konto o takiej nazwie już istnieje w rclone.")
            } else if !locked && !(conf::valid_cred(&id) && conf::valid_cred(&secret)) {
                Some("Client ID i Client secret są wymagane (bez spacji).")
            } else {
                None
            };
            if let Some(e) = err {
                st.set_add_error(e.into());
                return;
            }
            st.set_add_error("".into());
            st.set_add_busy(true);
            st.set_add_url("".into());
            st.set_add_status("Otwieram przeglądarkę — zaloguj się na konto Google i zezwól na dostęp…".into());
            cancel.store(false, Ordering::SeqCst);
            let (w, cancel, login_running) = (w.clone(), cancel.clone(), login_running.clone());
            login_running.store(true, Ordering::SeqCst);
            std::thread::spawn(move || {
                let result = {
                    let w2 = w.clone();
                    let on_url = move |url: String| {
                        let _ = w2.upgrade_in_event_loop(move |ui| ui.global::<AppState>().set_add_url(url.into()));
                    };
                    actions::add_account(&name, (!locked).then_some((id, secret)), on_url, &cancel)
                };
                let was_cancelled = cancel.load(Ordering::SeqCst);
                login_running.store(false, Ordering::SeqCst);
                let _ = w.upgrade_in_event_loop(move |ui| {
                    let st = ui.global::<AppState>();
                    st.set_add_busy(false);
                    match result {
                        Ok(()) => st.set_add_visible(false),
                        Err(_) if was_cancelled => st.set_add_visible(false),
                        Err(e) => st.set_add_error(e.into()),
                    }
                });
            });
        });
    }
    {
        let w = ui.as_weak();
        let cancel = cancel.clone();
        st.on_add_cancel(move || {
            let ui = w.upgrade().unwrap();
            let st = ui.global::<AppState>();
            if st.get_add_busy() {
                cancel.store(true, Ordering::SeqCst);
            } else {
                st.set_add_visible(false);
            }
        });
    }
    {
        let w = ui.as_weak();
        st.on_reconnect(move |name| {
            let ui = w.upgrade().unwrap();
            let st = ui.global::<AppState>();
            st.set_add_title(format!("Zaloguj ponownie: {name}").into());
            st.set_add_name(name);
            st.set_add_name_locked(true);
            st.set_add_error("".into());
            st.set_add_busy(false);
            st.set_add_visible(true);
        });
    }

    // --- start / open ---------------------------------------------------------------
    {
        let w = ui.as_weak();
        st.on_start(move |name| {
            let (w, name) = (w.clone(), name.to_string());
            std::thread::spawn(move || {
                if let Err(e) = systemd::start(&name) {
                    show_message(&w, "Nie udało się uruchomić usługi", e);
                }
            });
        });
    }
    {
        let w = ui.as_weak();
        st.on_stop(move |name| {
            let (w, name) = (w.clone(), name.to_string());
            std::thread::spawn(move || {
                // Asked at click time, not taken from the last poll: the answer is current, and it also covers
                // starting/failed accounts (cache scan) and the case where rclone does not answer (-1).
                let queued = match actions::pending_uploads(&name) {
                    actions::Pending::Files(0) => return stop_in_background(&w, name),
                    actions::Pending::Files(n) => n as i32,
                    actions::Pending::Unknown(_) => -1,
                };
                let _ = w.upgrade_in_event_loop(move |ui| {
                    let st = ui.global::<AppState>();
                    st.set_stop_name(name.into());
                    st.set_stop_queued(queued);
                    st.set_stop_visible(true);
                });
            });
        });
    }
    {
        let w = ui.as_weak();
        st.on_stop_cancel(move || w.upgrade().unwrap().global::<AppState>().set_stop_visible(false));
    }
    {
        let w = ui.as_weak();
        st.on_stop_confirm(move || {
            let ui = w.upgrade().unwrap();
            let st = ui.global::<AppState>();
            st.set_stop_visible(false);
            stop_in_background(&w, st.get_stop_name().to_string());
        });
    }
    {
        let w = ui.as_weak();
        st.on_copy_diagnosis(move |name| {
            let ui = w.upgrade().unwrap();
            ui.global::<AppState>().set_clip_text(diag::prompt(&name).into());
            ui.invoke_copy_clip();
        });
    }
    st.on_open_folder(|name| xdg_open(&systemd::mount_dir(&name).to_string_lossy()));
    st.on_open_url(|url| xdg_open(&url));

    // --- remove ---------------------------------------------------------------------
    {
        let w = ui.as_weak();
        st.on_remove_ask(move |name| {
            let ui = w.upgrade().unwrap();
            let st = ui.global::<AppState>();
            let queued = QUEUES.with(|q| q.borrow().iter().find(|(n, _)| n.as_str() == name.as_str()).map(|e| e.1).unwrap_or(0));
            st.set_remove_name(name);
            st.set_remove_queued(queued as i32);
            st.set_remove_visible(true);
        });
    }
    {
        let w = ui.as_weak();
        st.on_remove_cancel(move || w.upgrade().unwrap().global::<AppState>().set_remove_visible(false));
    }
    {
        let w = ui.as_weak();
        st.on_remove_confirm(move || {
            let ui = w.upgrade().unwrap();
            let st = ui.global::<AppState>();
            let name = st.get_remove_name().to_string();
            st.set_remove_visible(false);
            let w = w.clone();
            std::thread::spawn(move || {
                if let Err(e) = actions::remove_account(&name) {
                    show_message(&w, "Nie udało się usunąć konta", e);
                }
            });
        });
    }
    {
        let w = ui.as_weak();
        st.on_message_close(move || w.upgrade().unwrap().global::<AppState>().set_message_visible(false));
    }

    // --- poller: read-only, the mounts themselves are systemd services ---------------
    let w = ui.as_weak();
    std::thread::spawn(move || {
        let mut collector = Collector::default();
        loop {
            let accounts = collector.collect();
            if w.upgrade_in_event_loop(move |ui| apply(&ui, accounts)).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });

    let result = ui.run();
    // Closing the window mid-login must not leave rclone holding the OAuth port (53682) or a token-less account behind:
    // the login thread kills its child and rolls back when it sees `cancel`.
    cancel.store(true, Ordering::SeqCst);
    for _ in 0..30 {
        if !login_running.load(Ordering::SeqCst) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contents(m: &VecModel<i32>) -> Vec<i32> {
        (0..m.row_count()).map(|i| m.row_data(i).unwrap()).collect()
    }

    #[test]
    fn sync_makes_the_model_equal_to_the_new_rows() {
        let m = VecModel::from(vec![1, 2, 3]);
        for new in [vec![1, 2, 3], vec![1, 9, 3], vec![1, 9, 3, 4, 5], vec![7], vec![]] {
            sync(&m, new.clone());
            assert_eq!(contents(&m), new);
        }
    }
}
