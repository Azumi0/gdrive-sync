# Klucz OAuth: globalny w Ustawieniach, nadpisanie per konto

Data: 2026-12-21

## Cel

Client ID i Client secret nie są wkompilowane w aplikację (użytkownik podaje je w oknie „Dodaj konto”, trafiają do `rclone.conf`). Brakuje wygodnej zmiany klucza dla istniejących kont, np. po założeniu nowego projektu w Google Cloud albo rotacji secretu. Dziś trzeba usunąć konto i dodać je od nowa albo edytować `rclone.conf` ręcznie.

## Ograniczenia, które kształtują projekt

- Refresh token Google jest związany z klientem OAuth. Po zmianie klucza konto musi zalogować się ponownie.
- Działający `rclone mount` trzyma klienta OAuth z chwili startu. Nowego tokenu (z nowego klienta) nie odświeży, więc po zmianie klucza usługę trzeba zrestartować.
- rclone potrzebuje `client_id`/`client_secret` w sekcji konta w `rclone.conf`.

## Przechowywanie

- **Klucz globalny**: plik `settings` w `$XDG_CONFIG_HOME/gdrive-sync/` (domyślnie `~/.config/gdrive-sync/settings`), uprawnienia `0600`, dwie linie `client_id = …` i `client_secret = …`. Brak pliku oznacza „klucz globalny nieustawiony”.
- **Klucz konta**: jak dziś, `client_id`/`client_secret` w sekcji konta w `rclone.conf` (`0600`).
- **Znacznik nadpisania**: `gdrive_sync_own_client = true` w sekcji konta oznacza konto z własnym kluczem. Brak znacznika oznacza konto na kluczu globalnym. rclone ignoruje nieznane klucze (tak samo jak istniejący znacznik `gdrive_sync`).
- Keyring (Secret Service) odrzucony: refresh token, cenniejszy niż client secret, i tak leży w `rclone.conf`, a usługa systemd nie ma dostępu do keyringa sesji graficznej.

## UI

### Okno Ustawienia

- Nowy przycisk „Ustawienia” w nagłówku okna głównego.
- Pola: Client ID, Client secret (maskowany). Przyciski: Zapisz, Anuluj.
- Walidacja: `conf::valid_cred` dla obu pól.
- Gdy klucz globalny nie jest ustawiony, pola wypełniają się z `conf::existing_client`.
- Zapis zmienia tylko plik `settings` i nie rusza żadnego konta. Pod polami stoi podpowiedź: konta na kluczu globalnym przełączysz na nowy klucz przyciskiem „Zaloguj ponownie”.

### Dodaj konto / Zaloguj ponownie

- Checkbox „Własny klucz dla tego konta”. Gdy jest zaznaczony, pokazuje pola Client ID i Client secret.
- **Dodaj konto, klucz globalny ustawiony**: checkbox domyślnie odznaczony, a konto dostaje klucz globalny. Zaznaczony: konto dostaje podany klucz i znacznik.
- **Dodaj konto, klucz globalny nieustawiony**: checkboxa nie ma, pola są widoczne i wymagane. Po udanym dodaniu konta podany klucz zapisuje się także jako globalny, a konto nie dostaje znacznika.
- **Zaloguj ponownie**: checkbox zaznaczony, gdy konto ma znacznik. Pola wypełnione aktualnym kluczem konta. Gdy klucz globalny nie jest ustawiony, zachowanie jak dziś (bez checkboxa i bez pól, klucz konta bez zmian).

### Oznaczenie „stary klucz”

- Konto bez znacznika, którego `client_id` różni się od globalnego, ma przy stanie dopisek „stary klucz — zaloguj ponownie”, a po najechaniu podpowiedź z wyjaśnieniem.
- Bez ustawionego klucza globalnego nic nie jest oznaczane.

## Przepływ zmiany klucza przy „Zaloguj ponownie”

Klucz docelowy: pola formularza (checkbox zaznaczony) albo klucz globalny (odznaczony). Znacznik docelowy: obecny, gdy checkbox jest zaznaczony.

1. Jeśli klucz i znacznik docelowy są takie jak w sekcji konta, wszystko działa jak dziś: `rclone config reconnect`, potem `systemd::restart_unless_running`.
2. W przeciwnym razie:
   1. Jeśli usługa działa i ma pliki w kolejce, aplikacja pokazuje to samo potwierdzenie co przy „Zatrzymaj” (przed otwarciem przeglądarki). Odmowa kończy przepływ bez zmian.
   2. Aplikacja zapamiętuje obecne `client_id`, `client_secret` i znacznik.
   3. Zapisuje klucz i znacznik docelowy przez `rclone config update <name> client_id … client_secret … gdrive_sync_own_client … config_refresh_token=false --non-interactive`. Usunięcie znacznika zapisuje pustą wartość, którą odczyt traktuje jak brak.
   4. Uruchamia `rclone config reconnect`, jak dziś.
   5. Gdy logowanie się nie uda albo zostanie anulowane, przywraca zapamiętane wartości tym samym `config update` i zwraca błąd (anulowanie zamyka okno jak dziś). Jeśli samo przywrócenie się nie uda, komunikat błędu mówi to wprost, tak jak dziś przy nieudanym wycofaniu nowego konta.
   6. Po udanym logowaniu restartuje usługę (`systemctl --user restart`) bez względu na to, czy działała. Błąd restartu daje `AddOutcome::ServiceError { created: false, .. }`.
3. Komunikat `KeptRunning` („Usługa działa dalej na poprzednim logowaniu”) zostaje tylko dla ścieżki z punktu 1.

Dodawanie konta zostaje jak dziś (`append_section` plus `reconnect` plus wycofanie przez `config delete`), poza wyborem klucza i dopisaniem znacznika do `new_section`.

## Do zweryfikowania przy planie

- Czy `rclone config reconnect` zachowuje stary token, gdy autoryzacja się nie uda albo zostanie przerwana. Od tego zależy, czy przywrócenie klucza w kroku 2.5 wystarczy, żeby konto działało dalej.
- Czy `rclone config update … config_refresh_token=false --non-interactive` na pewno nie uruchamia autoryzacji Drive przy zmianie `client_id`. `install.sh:86` używa tego wzorca, ale tylko dla znacznika.

## Testy

- `conf.rs` (jednostkowe): odczyt znacznika, wykrywanie „starego klucza”, odczyt i zapis pliku `settings` (w tym `0600`, brak pliku, uszkodzona zawartość), `new_section` ze znacznikiem i bez.
- `tests/relogin_with_fake_systemctl.rs` (z fałszywym rclone/systemctl):
  - zmiana klucza: `config update` przed `reconnect`, restart po sukcesie,
  - anulowanie lub błąd logowania: klucz i znacznik przywrócone, brak restartu,
  - logowanie bez zmiany klucza: bez `config update`, zachowanie `restart_unless_running` jak dziś.
- `tests/login_with_fake_rclone.rs`: pierwsze konto zapisuje klucz globalny, kolejne bez checkboxa dostaje klucz globalny.

## Poza zakresem

- Keyring i szyfrowanie `rclone.conf`.
- Przełączanie wszystkich kont na nowy klucz jednym kliknięciem.
- Eksport i import ustawień.
- Zmiany w `install.sh` (adoptuje istniejące konta bez znacznika, czyli jako konta na kluczu globalnym).
