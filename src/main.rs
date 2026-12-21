use gdrive_sync::actions::{self, AddOutcome, Login, Pending};
use gdrive_sync::collect::{Collector, Health as Sys, Snapshot, human_size};
use gdrive_sync::rc::Kind;
use gdrive_sync::systemd::TemplateStatus;
use gdrive_sync::{conf, diag, settings, systemd};
use slint::{ComponentHandle, Model, VecModel};
use std::cell::RefCell;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

slint::include_modules!();

thread_local! {
    // UI-thread only; the poller thread reaches them through upgrade_in_event_loop.
    static MODELS: RefCell<Option<(Rc<VecModel<AccountRow>>, Rc<VecModel<TransferRow>>)>> = const { RefCell::new(None) };
}

struct BusyGuard {
    flag: Arc<AtomicBool>,
    ui: Option<slint::Weak<AppWindow>>,
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
        if let Some(ui) = self.ui.take() {
            let _ = ui.upgrade_in_event_loop(|ui| ui.global::<AppState>().set_action_busy(false));
        }
    }
}

fn try_acquire(flag: &Arc<AtomicBool>) -> Option<BusyGuard> {
    flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .ok()
        .map(|_| BusyGuard { flag: flag.clone(), ui: None })
}

fn try_acquire_action(flag: &Arc<AtomicBool>, ui: &AppWindow) -> Option<BusyGuard> {
    try_acquire(flag).map(|mut g| {
        ui.global::<AppState>().set_action_busy(true);
        g.ui = Some(ui.as_weak());
        g
    })
}

fn any_modal_open(st: &AppState) -> bool {
    st.get_add_visible() || st.get_remove_visible() || st.get_stop_visible() || st.get_info_visible() || st.get_message_visible() || st.get_settings_visible()
}

fn close_modals(st: &AppState) {
    if !st.get_add_busy() {
        st.set_add_visible(false);
    }
    st.set_remove_visible(false);
    st.set_stop_visible(false);
    st.set_info_visible(false);
    st.set_settings_visible(false);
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

fn apply(ui: &AppWindow, snap: Snapshot) {
    let st = ui.global::<AppState>();
    let has_conf_error = !snap.conf_error.is_empty();
    st.set_conf_error(snap.conf_error.into());
    let rows: Vec<AccountRow> = snap
        .accounts
        .iter()
        .map(|a| AccountRow {
            name: a.name.as_str().into(),
            path: format!("~/GoogleDrive/{}", a.name).into(),
            health: match a.health {
                Sys::Running => Health::Running,
                Sys::Starting => Health::Starting,
                Sys::Stopping => Health::Stopping,
                Sys::Stopped => Health::Stopped,
                Sys::Failed => Health::Failed,
            },
            detail: a.detail.as_str().into(),
            queued: a.queued.map(|q| i32::try_from(q).unwrap_or(i32::MAX)).unwrap_or(-1),
        })
        .collect();
    let mut transfers: Vec<(u8, TransferRow)> = Vec::new();
    for a in &snap.accounts {
        for t in &a.transfers {
            let frac = if t.size > 0 { (t.bytes as f32 / t.size as f32).clamp(0.0, 1.0) } else { 0.0 };
            let (order, kind, progress, detail) = match t.kind {
                Kind::Uploading => (0, TransferKind::Uploading, frac, format!("{:.0}%", frac * 100.0)),
                Kind::Queued => (1, TransferKind::Queued, -1.0, t.starts_in.map(|s| format!("za {s} s")).unwrap_or_default()),
                Kind::Downloading => (2, TransferKind::Downloading, frac, format!("{:.0}%", frac * 100.0)),
            };
            transfers.push((
                order,
                TransferRow { account: a.name.as_str().into(), name: t.name.as_str().into(), size: human_size(t.size).into(), kind, progress, detail: detail.into() },
            ));
        }
    }
    transfers.sort_by_key(|(o, _)| *o);
    let known_sum: usize = snap.accounts.iter().filter_map(|a| a.queued).sum();
    let any_unknown = snap.accounts.iter().any(|a| a.queued.is_none());
    let summary = if has_conf_error {
        "?".to_string()
    } else {
        match (known_sum, any_unknown) {
            (0, true) => "?".to_string(),
            (n, true) => format!("{n}+"),
            (n, false) => n.to_string(),
        }
    };
    st.set_summary_queued(summary.into());
    MODELS.with(|m| {
        if let Some((am, tm)) = m.borrow().as_ref() {
            sync(am, rows);
            sync(tm, transfers.into_iter().map(|(_, r)| r).collect());
        }
    });
}

fn stop_in_background(w: &slint::Weak<AppWindow>, name: String, guard: BusyGuard, wake: mpsc::Sender<()>) {
    let w = w.clone();
    std::thread::spawn(move || {
        let _guard = guard;
        if let Err(e) = systemd::disable_now(&name) {
            show_message(&w, "Nie udało się zatrzymać usługi", e);
        }
        let _ = wake.send(());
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
            if st.get_add_busy() {
                return;
            }
            close_modals(&st);
            st.set_unit_version(
                match systemd::installed_status() {
                    TemplateStatus::Missing => "jeszcze nie zainstalowany (instaluje się przy dodaniu pierwszego konta)".to_string(),
                    TemplateStatus::Symlink(Some(v)) => format!("{v} (dowiązanie symboliczne — aplikacja go nie modyfikuje)"),
                    TemplateStatus::Symlink(None) => "dowiązanie symboliczne — aplikacja go nie modyfikuje".to_string(),
                    TemplateStatus::Installed(Some(v)) if v == systemd::APP_VERSION => format!("{v} (aktualny)"),
                    TemplateStatus::Installed(Some(v)) if !systemd::should_replace(Some(&v)) => format!("{v} (nowszy niż aplikacja — aplikacja go nie modyfikuje)"),
                    TemplateStatus::Installed(Some(v)) => format!("{v} (starszy niż aplikacja; zostanie podmieniony przy następnym dodaniu lub uruchomieniu konta, stara kopia trafi do .bak)"),
                    TemplateStatus::Installed(None) => "bez numeru wersji (zostanie podmieniony przy następnym dodaniu lub uruchomieniu konta, stara kopia trafi do .bak)".to_string(),
                    TemplateStatus::Error(e) => format!("nie można odczytać ({e})"),
                }
                .into(),
            );
            st.set_info_visible(true);
        });
    }
    MODELS.with(|m| *m.borrow_mut() = Some((accounts_model, transfers_model)));

    let cancel = Arc::new(AtomicBool::new(false));
    let login_running = Arc::new(AtomicBool::new(false));
    let action_busy = Arc::new(AtomicBool::new(false));
    let (wake_tx, wake_rx) = mpsc::channel::<()>();

    // --- settings: the global OAuth client -------------------------------------------
    {
        let w = ui.as_weak();
        st.on_settings_open(move || {
            let ui = w.upgrade().unwrap();
            let st = ui.global::<AppState>();
            if st.get_add_busy() {
                return;
            }
            close_modals(&st);
            let (id, secret) = settings::load().or_else(|| conf::existing_client(&conf::read())).unwrap_or_default();
            st.set_settings_client_id(id.into());
            st.set_settings_client_secret(secret.into());
            st.set_settings_error("".into());
            st.set_settings_visible(true);
        });
    }
    {
        let w = ui.as_weak();
        let wake = wake_tx.clone();
        st.on_settings_save(move || {
            let ui = w.upgrade().unwrap();
            let st = ui.global::<AppState>();
            let (id, secret) = (st.get_settings_client_id().trim().to_string(), st.get_settings_client_secret().trim().to_string());
            match settings::save(&id, &secret) {
                Ok(()) => {
                    st.set_settings_visible(false);
                    let _ = wake.send(()); // re-poll now, so accounts on the old key say so at once
                }
                Err(e) => st.set_settings_error(e.into()),
            }
        });
    }
    {
        let w = ui.as_weak();
        st.on_settings_cancel(move || w.upgrade().unwrap().global::<AppState>().set_settings_visible(false));
    }

    // --- add / re-login -------------------------------------------------------------
    {
        let w = ui.as_weak();
        st.on_add_open(move || {
            let ui = w.upgrade().unwrap();
            let st = ui.global::<AppState>();
            if st.get_add_busy() {
                return;
            }
            close_modals(&st);
            let (id, secret) = conf::existing_client(&conf::read()).unwrap_or_default();
            st.set_add_title("Dodaj konto Google".into());
            st.set_add_name("".into());
            st.set_add_name_locked(false);
            st.set_add_client_id(id.into());
            st.set_add_client_secret(secret.into());
            st.set_add_has_global(settings::load().is_some());
            st.set_add_own_client(false);
            st.set_add_warning("".into());
            st.set_add_error("".into());
            st.set_add_busy(false);
            st.set_add_visible(true);
        });
    }
    {
        let w = ui.as_weak();
        let (cancel, login_running, wake) = (cancel.clone(), login_running.clone(), wake_tx.clone());
        st.on_add_submit(move || {
            let ui = w.upgrade().unwrap();
            let st = ui.global::<AppState>();
            let name = st.get_add_name().trim().to_string();
            let locked = st.get_add_name_locked();
            let (id, secret) = (st.get_add_client_id().trim().to_string(), st.get_add_client_secret().trim().to_string());
            let text = match conf::read_checked() {
                Ok(t) => t,
                Err(e) => {
                    st.set_add_error(e.into());
                    return;
                }
            };
            let current = if locked { conf::account_client(&text, &name) } else { None };
            let (login, switches) = actions::form_login(locked, settings::load(), st.get_add_own_client(), (&id, &secret), current.as_ref());
            let bad_cred = matches!(&login, Login::New(c) | Login::Again(Some(c)) if !(conf::valid_cred(&c.id) && conf::valid_cred(&c.secret)));
            let err = if !conf::valid_name(&name) {
                Some("Nazwa: 1–32 znaków, zaczyna się od litery lub cyfry, dalej litery, cyfry, _ lub -.")
            } else if !locked && conf::exists(&text, &name) {
                Some("Konto o takiej nazwie już istnieje w rclone.")
            } else if bad_cred {
                Some("Client ID i Client secret są wymagane (bez spacji).")
            } else {
                None
            };
            if let Some(e) = err {
                st.set_add_error(e.into());
                return;
            }
            // Switching the key restarts the mount: say so once, and go on at the second click.
            if switches && st.get_add_warning().is_empty() {
                st.set_add_error("".into());
                st.set_add_warning(format!("Zmiana klucza OAuth: po zalogowaniu usługa {name} zostanie zrestartowana, a pliki otwarte w ~/GoogleDrive/{name} zostaną zamknięte. Niewysłane pliki wyślą się po restarcie.").into());
                return;
            }
            // Also held by a removal, so a re-login can never restart a mount that is being removed.
            let Some(guard) = try_acquire(&login_running) else {
                st.set_add_error("Trwa inna operacja na koncie — spróbuj za chwilę.".into());
                return;
            };
            st.set_add_name(name.as_str().into());
            st.set_add_error("".into());
            st.set_add_busy(true);
            st.set_add_url("".into());
            st.set_add_status("Otwieram przeglądarkę — zaloguj się na konto Google i zezwól na dostęp…".into());
            cancel.store(false, Ordering::SeqCst);
            let (w, cancel, wake) = (w.clone(), cancel.clone(), wake.clone());
            std::thread::spawn(move || {
                let _guard = guard;
                let result = {
                    let w2 = w.clone();
                    let on_url = move |url: String| {
                        let _ = w2.upgrade_in_event_loop(move |ui| ui.global::<AppState>().set_add_url(url.into()));
                    };
                    actions::add_account(&name, login, on_url, &cancel)
                };
                let was_cancelled = cancel.load(Ordering::SeqCst);
                let _ = wake.send(());
                let _ = w.upgrade_in_event_loop(move |ui| {
                    let st = ui.global::<AppState>();
                    st.set_add_busy(false);
                    match result {
                        Ok(AddOutcome::Ready) => {
                            st.set_add_visible(false);
                            // The cancel came after the new key's login landed: the switch stands, which the user did not expect.
                            if was_cancelled && switches {
                                st.set_message_title("Klucz OAuth został zmieniony".into());
                                st.set_message_text(format!(
                                    "Logowanie nowym kluczem zakończyło się, zanim anulowanie zadziałało, więc konto {name} zostało na nowym kluczu, a jego usługa została zrestartowana."
                                ).into());
                                st.set_message_visible(true);
                            }
                        }
                        Ok(AddOutcome::KeptRunning) => {
                            st.set_add_visible(false);
                            // Which Google account was chosen is unknown (rclone's drive backend has no userinfo), so always say it.
                            st.set_message_title("Usługa działa dalej na poprzednim logowaniu".into());
                            st.set_message_text(format!(
                                "Nowe logowanie jest zapisane. Usługa {name} działała, więc aplikacja jej nie restartowała, żeby nie przerwać pracy na otwartych plikach. Jeśli wybrano to samo konto Google co wcześniej, nie musisz nic robić. Jeśli inne, zatrzymaj i uruchom usługę. Bez tego folder przełączy się na nowe konto dopiero wtedy, gdy rclone odświeży token, czyli w ciągu godziny."
                            ).into());
                            st.set_message_visible(true);
                        }
                        Ok(AddOutcome::ServiceError { created, error }) => {
                            st.set_add_visible(false);
                            st.set_message_title(
                                if created {
                                    "Konto dodane, ale usługa nie wystartowała"
                                } else {
                                    "Logowanie zapisane, ale usługa nie wystartowała"
                                }
                                .into(),
                            );
                            let note = if was_cancelled && switches {
                                "Logowanie nowym kluczem zakończyło się, zanim anulowanie zadziałało, więc konto zostało na nowym kluczu.\n\n"
                            } else {
                                ""
                            };
                            st.set_message_text(format!("{note}{error}").into());
                            st.set_message_visible(true);
                        }
                        Err(e) if was_cancelled => {
                            st.set_add_visible(false);
                            let title = if e.contains(actions::RESTORE_FAILED) {
                                Some("Nie udało się przywrócić poprzedniego klucza")
                            } else if e.contains(actions::ROLLBACK_FAILED) {
                                Some("Nie udało się wycofać nowego konta")
                            } else {
                                None
                            };
                            if let Some(title) = title {
                                st.set_message_title(title.into());
                                st.set_message_text(e.into());
                                st.set_message_visible(true);
                            }
                        }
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
            if st.get_add_busy() {
                return;
            }
            close_modals(&st);
            let current = conf::account_client(&conf::read(), &name);
            st.set_add_has_global(settings::load().is_some());
            st.set_add_own_client(current.as_ref().is_some_and(|c| c.own));
            let (id, secret) = current.map(|c| (c.id, c.secret)).unwrap_or_default();
            st.set_add_client_id(id.into());
            st.set_add_client_secret(secret.into());
            st.set_add_warning("".into());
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
        let (busy, wake) = (action_busy.clone(), wake_tx.clone());
        st.on_start(move |name| {
            let ui = w.upgrade().unwrap();
            let Some(guard) = try_acquire_action(&busy, &ui) else { return };
            let (w, name, wake) = (w.clone(), name.to_string(), wake.clone());
            std::thread::spawn(move || {
                let _guard = guard;
                if let Err(e) = systemd::start(&name) {
                    show_message(&w, "Nie udało się uruchomić usługi", e);
                }
                let _ = wake.send(());
            });
        });
    }
    {
        let w = ui.as_weak();
        let (busy, wake) = (action_busy.clone(), wake_tx.clone());
        st.on_stop(move |name| {
            let ui = w.upgrade().unwrap();
            let Some(guard) = try_acquire_action(&busy, &ui) else { return };
            let (w, name, wake) = (w.clone(), name.to_string(), wake.clone());
            std::thread::spawn(move || {
                // Asked at click time, not taken from the last poll: the answer is current, and it also covers
                // starting/failed accounts (cache scan) and the case where rclone does not answer (-1).
                let warning = match actions::pending_uploads(&name) {
                    Pending::Files(0) => return stop_in_background(&w, name, guard, wake),
                    Pending::Files(n) => format!(
                        "{}. Zatrzymanie nie kończy wysyłania: niewysłane pliki zostaną wysłane dopiero po ponownym uruchomieniu usługi (przyciskiem Uruchom). Usługa nie wystartuje sama po zalogowaniu, dopóki jej nie uruchomisz.",
                        actions::polish_waiting(n)
                    ),
                    Pending::Stale(n) => format!(
                        "{} (w tym w innym katalogu cache rclone, np. sprzed zmiany flag mountu). Usługa nie wystartuje sama po zalogowaniu, dopóki jej nie uruchomisz.",
                        actions::polish_waiting(n)
                    ),
                    Pending::Unknown(_) => {
                        "Nie mogę sprawdzić, czy są pliki czekające na wysłanie. Zatrzymanie nie kończy wysyłania: niewysłane pliki zostaną wysłane dopiero po ponownym uruchomieniu usługi (przyciskiem Uruchom). Usługa nie wystartuje sama po zalogowaniu, dopóki jej nie uruchomisz."
                            .into()
                    }
                };
                drop(guard);
                let _ = w.upgrade_in_event_loop(move |ui| {
                    let st = ui.global::<AppState>();
                    if any_modal_open(&st) {
                        return;
                    }
                    st.set_stop_name(name.into());
                    st.set_stop_warning(warning.into());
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
        let (busy, wake) = (action_busy.clone(), wake_tx.clone());
        st.on_stop_confirm(move || {
            let ui = w.upgrade().unwrap();
            let Some(guard) = try_acquire_action(&busy, &ui) else { return };
            let st = ui.global::<AppState>();
            st.set_stop_visible(false);
            stop_in_background(&w, st.get_stop_name().to_string(), guard, wake.clone());
        });
    }
    {
        let w = ui.as_weak();
        st.on_copy_diagnosis(move |name| {
            let (w, name) = (w.clone(), name.to_string());
            std::thread::spawn(move || {
                let text = diag::prompt(&name);
                let _ = w.upgrade_in_event_loop(move |ui| {
                    let st = ui.global::<AppState>();
                    st.set_clip_text(text.into());
                    ui.invoke_copy_clip();
                    st.set_copied_account(name.into());
                });
            });
        });
    }
    st.on_open_folder(|name| xdg_open(&systemd::mount_dir(&name).to_string_lossy()));
    st.on_open_url(|url| xdg_open(&url));

    // --- remove ---------------------------------------------------------------------
    {
        let w = ui.as_weak();
        let busy = action_busy.clone();
        st.on_remove_ask(move |name| {
            let ui = w.upgrade().unwrap();
            let Some(guard) = try_acquire_action(&busy, &ui) else { return };
            let (w, name) = (w.clone(), name.to_string());
            std::thread::spawn(move || {
                let _guard = guard;
                // Asked live (covering active RC, stale cache dirs, and stopped/failed cache scan); remove_account re-checks again.
                // Empty = removal allowed; otherwise the same reason remove_account would give.
                let warning = actions::may_remove(actions::pending_uploads(&name)).err().unwrap_or_default();
                let _ = w.upgrade_in_event_loop(move |ui| {
                    let st = ui.global::<AppState>();
                    if any_modal_open(&st) {
                        return;
                    }
                    st.set_remove_name(name.into());
                    st.set_remove_warning(warning.into());
                    st.set_remove_visible(true);
                });
            });
        });
    }
    {
        let w = ui.as_weak();
        st.on_remove_cancel(move || w.upgrade().unwrap().global::<AppState>().set_remove_visible(false));
    }
    {
        let w = ui.as_weak();
        let (busy, login_running, wake) = (action_busy.clone(), login_running.clone(), wake_tx.clone());
        st.on_remove_confirm(move || {
            let ui = w.upgrade().unwrap();
            let Some(guard) = try_acquire_action(&busy, &ui) else { return };
            let st = ui.global::<AppState>();
            st.set_remove_visible(false);
            // A login running meanwhile could restart the mount between the checks and the cache removal.
            let Some(login_guard) = try_acquire(&login_running) else {
                show_message(&w, "Nie udało się usunąć konta", "Trwa logowanie — dokończ je albo anuluj i spróbuj ponownie.".into());
                return;
            };
            let name = st.get_remove_name().to_string();
            let (w, wake) = (w.clone(), wake.clone());
            std::thread::spawn(move || {
                let _guards = (guard, login_guard);
                if let Err(e) = actions::remove_account(&name) {
                    show_message(&w, "Nie udało się usunąć konta", e);
                }
                let _ = wake.send(());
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
            let snap = collector.collect();
            if w.upgrade_in_event_loop(move |ui| apply(&ui, snap)).is_err() {
                break;
            }
            match wake_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(()) => {
                    collector.invalidate_transient();
                    while wake_rx.try_recv().is_ok() {}
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    let unsettled = actions::recover_switches();
    if !unsettled.is_empty() {
        show_message(
            &ui.as_weak(),
            "Nie udało się dokończyć zmiany klucza OAuth",
            format!("Aplikacja została zamknięta w trakcie zmiany klucza i nie mogła jej teraz dokończyć. Spróbuje ponownie przy następnym uruchomieniu.\n\n{}", unsettled.join("\n")),
        );
    }
    let result = ui.run();
    // Closing the window mid-login must not leave rclone holding the OAuth port (53682) or a token-less account behind:
    // the login thread kills its child and rolls back when it sees `cancel`. A stop/start/remove already running is
    // let finish, so the account is not left half-removed.
    cancel.store(true, Ordering::SeqCst);
    for _ in 0..300 {
        if !login_running.load(Ordering::SeqCst) && !action_busy.load(Ordering::SeqCst) {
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
