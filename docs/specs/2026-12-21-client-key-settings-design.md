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

- Konto bez znacznika, którego `client_id` różni się od globalnego (także konto bez `client_id`, czyli na wbudowanym kliencie rclone), ma w wierszu szczegółów tekst: „Stary klucz OAuth: konto używa poprzedniego klucza globalnego. „Zaloguj ponownie” przełączy je na klucz z Ustawień.” (dopisany po „ · ” do innego szczegółu, np. ostatniej linii logu).
- Bez ustawionego klucza globalnego nic nie jest oznaczane.

## Przepływ zmiany klucza przy „Zaloguj ponownie”

Klucz docelowy: pola formularza (checkbox zaznaczony) albo klucz globalny (odznaczony). Znacznik docelowy: obecny, gdy checkbox jest zaznaczony.

1. Jeśli `client_id` i `client_secret` docelowe są takie jak w sekcji konta, wszystko działa jak dziś: `rclone config reconnect`, potem `systemd::restart_unless_running`. Gdy różni się tylko znacznik, aplikacja zapisuje go w `rclone.conf` przed logowaniem, bez ostrzeżenia i bez restartu (token pasuje do klucza bez względu na znacznik).
2. Gdy różni się `client_id` albo `client_secret`:
   1. Pierwsze kliknięcie „Zaloguj w przeglądarce” niczego nie zmienia: okno pokazuje ostrzeżenie (usługa zostanie zrestartowana, pliki otwarte w `~/GoogleDrive/<nazwa>` zostaną zamknięte, niewysłane wyślą się po restarcie), a przycisk zmienia się na „Zmień klucz i zaloguj”. Dopiero drugie kliknięcie uruchamia przepływ. (Okno potwierdzenia „Zatrzymaj” nie może się pokazać, gdy okno logowania jest otwarte, a restart nie gubi kolejki, więc nie sprawdzamy jej tutaj.)
   2. Aplikacja zapamiętuje obecne `client_id`, `client_secret` i znacznik.
   3. Zapisuje klucz i znacznik docelowy bezpośrednio w `rclone.conf` (nie przez `rclone config update`: secret w argumentach polecenia byłby widoczny w `ps`, a README obiecuje, że tak nie jest). Zapis podmienia plik atomowo (plik tymczasowy `0600` w tym samym katalogu, potem `rename`, dowiązanie symboliczne zapisywane w swój cel), usuwa każde wystąpienie zmienianych kluczy we wszystkich blokach `[nazwa]` i dopisuje nowe za ostatnią linią klucza ostatniego bloku. Brak znacznika albo pusty klucz oznacza usunięcie linii.
   4. Uruchamia `rclone config reconnect`, jak dziś.
   5. Gdy logowanie się nie uda albo zostanie anulowane, przywraca zapamiętane wartości tym samym zapisem i zwraca błąd (anulowanie zamyka okno jak dziś). Jeśli samo przywrócenie się nie uda, komunikat błędu mówi to wprost, tak jak dziś przy nieudanym wycofaniu nowego konta. Wyjątek: jeśli rclone zdążył zapisać token z nowym, niepustym `refresh_token` innym niż przed zmianą (anulowanie po kroku w przeglądarce), zmiana się dokonała: aplikacja nie przywraca starego klucza i przechodzi do punktu 6. Sama zmiana tokenu dostępu nie wystarcza, bo działające montowanie odświeża go co godzinę, a Google przy tym zostawia `refresh_token` bez zmian.
   6. Po udanym logowaniu restartuje usługę (`systemctl --user restart`) bez względu na to, czy działała. Błąd restartu daje `AddOutcome::ServiceError { created: false, .. }`.
3. Komunikat `KeptRunning` („Usługa działa dalej na poprzednim logowaniu”) zostaje tylko dla ścieżki z punktu 1.

Dodawanie konta zostaje jak dziś (`append_section` plus `reconnect` plus wycofanie przez `config delete`), poza wyborem klucza i dopisaniem znacznika do `new_section`.

## Zweryfikowane (rclone v1.69.3, 2026-12-21)

- `rclone config reconnect` przerwany (`kill`) albo z odmową w przeglądarce (`error=access_denied`) zostawia `rclone.conf` bez zmian, razem ze starym tokenem. Przywrócenie klucza w kroku 2.5 wystarcza, żeby konto działało dalej.
- `rclone config update` nie jest używany do klucza (zob. krok 2.3), więc jego zachowanie przy zmianie `client_id` nie ma znaczenia.

## Testy

- `conf.rs` (jednostkowe): odczyt znacznika, wykrywanie „starego klucza”, przepisywanie sekcji (duplikaty, komentarze, brak sekcji), atomowy zapis `0600` przez dowiązanie symboliczne, `new_section` ze znacznikiem i bez.
- `settings.rs` (jednostkowe): odczyt i zapis pliku `settings` (w tym `0600`, brak pliku, uszkodzona zawartość).
- `tests/relogin_with_fake_systemctl.rs` (z fałszywym rclone/systemctl):
  - zmiana klucza: nowy klucz w `rclone.conf` przed `reconnect`, restart po sukcesie,
  - anulowanie lub błąd logowania: klucz i znacznik przywrócone, brak restartu,
  - logowanie bez zmiany klucza: zachowanie `restart_unless_running` jak dziś,
  - pierwsze konto zapisuje klucz globalny, kolejne go nie nadpisuje.
- Fałszywy rclone w tym teście dopisuje token zamiast nadpisywać cały plik, żeby asercje o kluczu miały sens.

## README

- „Klient OAuth” i „Użycie”: klucz globalny, checkbox „Własny klucz dla tego konta”, okno Ustawienia, „Zaloguj ponownie” ze zmianą klucza restartuje usługę.
- „Bezpieczeństwo”: plik `settings` to drugie miejsce, gdzie client secret leży jawnym tekstem (`600`).

## Poza zakresem

- Keyring i szyfrowanie `rclone.conf`.
- Przełączanie wszystkich kont na nowy klucz jednym kliknięciem.
- Eksport i import ustawień.
- Zmiany w `install.sh` (adoptuje istniejące konta bez znacznika, czyli jako konta na kluczu globalnym).
