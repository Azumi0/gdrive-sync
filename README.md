# Google Drive Sync

Dyski Google zamontowane w `~/GoogleDrive/<konto>` jak „Dysk Google dla komputerów” w Windowsie: widzisz wszystkie pliki, a zawartość pobiera się dopiero przy otwarciu. Za mounty odpowiada [rclone](https://rclone.org/), a aplikacja okienkowa (Rust + Slint) pokazuje konta i stan wysyłania plików oraz dodaje i usuwa konta.

## Jak to działa

- Każde konto to osobna **usługa systemd użytkownika** `rclone-gdrive@<konto>.service` (szablon: [`rclone-gdrive@.service`](rclone-gdrive@.service)). Startuje po zalogowaniu i restartuje się po awarii.
- **Usługi działają niezależnie od okna.** Aplikacja tylko czyta ich stan (`systemctl --user`) i kolejkę wysyłania przez socket sterowania rclone (`$XDG_RUNTIME_DIR/rclone-gdrive-<konto>.sock`, dostępny tylko dla Twojego użytkownika, bez portu TCP). Zamknięcie okna niczego nie zatrzymuje.
- Mount używa `--vfs-cache-mode full`: pliki pobierają się przy otwarciu, a zapisy trafiają najpierw do pamięci podręcznej (`~/.cache/rclone`, domyślnie do 10 GB na konto) i po ok. 5 s są wysyłane na Dysk.
- Usunięcie pliku w `~/GoogleDrive/...` od razu usuwa go z Dysku, do kosza Google (30 dni). Nie ma lokalnej kopii, która mogłaby się rozjechać, ale też nie ma osobnego kosza lokalnego.

## Wymagania

- Linux z systemd (sesja użytkownika), FUSE 3 (`fusermount3`) i [rclone](https://rclone.org/install/) w `/usr/bin/rclone`, **w wersji 1.68.0 lub nowszej** (kolejka wysyłania `vfs/queue`; testowane z 1.69.3). Debian 12 i Ubuntu 24.04 mają w repozytorium starszą wersję: wtedy zainstaluj rclone ze strony projektu. Ze starszym rclone okno nie pokaże kolejki, a usunięcie działającego konta będzie zawsze odmawiane; `install.sh` odmawia instalacji.
- Do zbudowania aplikacji: Rust (`rustup`). Okno uruchomiono tylko w jednej sesji pulpitu (Wayland + XWayland); inne środowiska nie były sprawdzane.
- Własny klient OAuth Google (poniżej).

## Klient OAuth (jednorazowo)

Wspólny klient rclone ma przestać działać w 2026, więc użyj własnego. Jeden wystarczy dla obu kont.

1. W [Google Cloud Console](https://console.cloud.google.com/) utwórz projekt i włącz **Google Drive API**.
2. **Ekran zgody OAuth**: typ „Zewnętrzny”. W „Użytkownicy testowi” dodaj **adresy obu kont Google**, które chcesz podłączyć.
3. **Dane uwierzytelniające → Utwórz → Identyfikator klienta OAuth → Aplikacja komputerowa.** Skopiuj Client ID i Client secret.

Klucz wpisujesz raz: przy pierwszym koncie zapisuje się jako klucz globalny (przycisk „Ustawienia”), a kolejne konta używają go same.

Dopóki aplikacja jest w trybie „Testowanie”, token wygasa po **7 dniach** i konto trzeba zalogować ponownie (przycisk odświeżania w aplikacji). Opublikowanie aplikacji to wyłącza, ale Google pokaże wtedy ostrzeżenie o niezweryfikowanej aplikacji. Szczegóły: [dokumentacja rclone](https://rclone.org/drive/#making-your-own-client-id).

## Instalacja aplikacji

```bash
cargo build --release
install -Dm755 target/release/gdrive-sync ~/.local/bin/gdrive-sync
install -Dm644 ui/icons/app.svg ~/.local/share/icons/hicolor/scalable/apps/gdrive-sync.svg
install -Dm644 gdrive-sync.desktop ~/.local/share/applications/gdrive-sync.desktop
```

Upewnij się, że `~/.local/bin` jest w `PATH`. Uruchom `gdrive-sync` albo wybierz „Google Drive Sync” z menu aplikacji.

## Użycie

1. **Dodaj konto**: podaj nazwę (1–32 znaki, zaczyna się od litery lub cyfry, dalej litery, cyfry, `_`, `-`), Client ID i Client secret, kliknij „Zaloguj w przeglądarce” i zezwól na dostęp. Aplikacja zapisuje konto w `rclone.conf` (tam, gdzie szuka go rclone: `$RCLONE_CONFIG`, `~/.config/rclone/rclone.conf` albo stary `~/.rclone.conf`, jeśli tylko on istnieje), instaluje szablon usługi i włącza usługę. Pliki pojawiają się w `~/GoogleDrive/<nazwa>`. Usługa dostaje środowisko systemd, nie okna: jeśli `$RCLONE_CONFIG` albo `$XDG_CONFIG_HOME` ustawiasz tylko w powłoce, aplikacja (i `install.sh`) odmówi dodania konta, zamiast zapisać je tam, gdzie usługa go nie zobaczy. Uruchom ją wtedy z menu; dla samego `$RCLONE_CONFIG` wystarczy też `systemctl --user import-environment RCLONE_CONFIG`. Klucz pierwszego konta zapisuje się jako klucz globalny; kolejne konta używają go same, chyba że zaznaczysz „Własny klucz dla tego konta” i podasz inny.
2. **Okno główne**: liczba kont, stan każdego z nich (działa / uruchamianie / zatrzymane / błąd z ostatnią linią logu), liczba plików w kolejce i lista przesyłanych plików z postępem. Lista odświeża się co 2 s.
3. **Przyciski przy koncie** (każdy ma podpowiedź po najechaniu, także gdy jest nieaktywny): zatrzymaj/uruchom usługę, otwórz folder, zaloguj ponownie, usuń konto. „Zatrzymaj” wyłącza też start po zalogowaniu (`systemctl --user disable --now`), a „Uruchom” go przywraca (`enable --now`). Gdy w kolejce są pliki, zatrzymanie wymaga potwierdzenia. „Zaloguj ponownie” restartuje usługę tylko wtedy, gdy nie działa (np. jest w błędzie); działającej nie rusza, żeby nie odmontować otwartych plików, a rclone sam wczyta nowy token z `rclone.conf`, gdy stary przestanie działać. Wyjątek: gdy przy ponownym logowaniu zmieniasz klucz, czyli Client ID albo Client secret (np. przełączasz „Własny klucz dla tego konta” na inny klucz albo konto jest jeszcze na poprzednim kluczu globalnym), okno najpierw o tym ostrzega, a po zalogowaniu usługa jest zawsze restartowana, bo działająca trzyma stary klucz. Nieudane albo anulowane logowanie przywraca poprzedni klucz. Wyjątek: gdy anulujesz już po tym, jak rclone zapisał token nowego klucza, zmiana zostaje (aplikacja o tym mówi). Jeśli aplikację zamknięto siłą w trakcie zmiany, przy następnym uruchomieniu dokańcza ją albo wycofuje według tej samej zasady. Samo przełączenie checkboxa przy tym samym kluczu loguje ponownie jak zwykle, bez ostrzeżenia i restartu; wybór zapisuje się dopiero po udanym logowaniu. Aplikacja nie wie, które konto Google wybrano (backend Drive w rclone tego nie podaje), więc po ponownym logowaniu działającego konta bez zmiany klucza zawsze przypomina: jeśli to **inne** konto, zatrzymaj i uruchom usługę, żeby przełączyć się od razu. Przy koncie w stanie „błąd” przycisk „Kopiuj prompt diagnostyczny” kopiuje do schowka gotowy prompt dla Claude Code (ścieżki, komendy, ostatnie linie logu rclone, bez sekretów).
4. **Usuń konto** zatrzymuje usługę i kasuje konto z rclone (razem z tokenem). Pliki na Dysku nie są ruszane. Usunięcie jest odmawiane, dopóki czekają niewysłane pliki albo nie da się tego sprawdzić; po usunięciu kasowany jest też cache rclone tego konta. Jeśli niewysłane pliki wyjdą dopiero po zatrzymaniu usługi (np. plik był otwarty), usługa zostaje zatrzymana i aplikacja o tym mówi: uruchom ją, żeby pliki się wysłały. Dostęp aplikacji możesz dodatkowo odebrać na [myaccount.google.com/permissions](https://myaccount.google.com/permissions).
5. **Ustawienia** (przycisk w nagłówku): klucz globalny. Zmiana nie rusza istniejących kont, bo token Google jest przypisany do klucza: konta na poprzednim kluczu globalnym działają dalej i mają dopisek „Stary klucz OAuth”, a „Zaloguj ponownie” przełącza je na nowy klucz. Dotyczy to także zmiany samego Client secret: jeśli unieważnisz stary secret w Google Cloud, konta z dopiskiem przestaną działać przy najbliższym odświeżeniu tokenu, dopóki nie zalogujesz ich ponownie. Klucz globalny leży w `~/.config/gdrive-sync/settings` (albo `$XDG_CONFIG_HOME/gdrive-sync/settings`).

Kolejka wysyłania:

- Zatrzymanie usługi **nie kończy** wysyłania. Pliki czekające w kolejce zostają w pamięci podręcznej i są wysyłane po następnym starcie **tego samego konta**. Dlatego aplikacja odmawia usunięcia konta, dopóki w kolejce są pliki.
- Plik zapisany na ułamek sekundy przed zatrzymaniem usługi albo wylogowaniem (zanim trafi do kolejki) może zostać utracony. To samo dotyczy pliku zapisywanego w trakcie zamykania.

## Które konta pokazuje okno

Tylko te, które sama dodała (sekcja w `rclone.conf` ze znacznikiem `gdrive_sync = true`). Twoje własne remote'y Google Drive w `rclone.conf` są ignorowane: nie pojawiają się na liście i nie da się ich z okna usunąć.

Konto utworzone wcześniej (starszą wersją aplikacji albo ręcznie) wpuścisz do okna tak: `rclone config update NAZWA gdrive_sync true config_refresh_token=false --non-interactive >/dev/null` (nie zmienia usługi; `./install.sh NAZWA` robi to samo i dodatkowo ją włącza).

## Bez okna (tylko terminal)

```bash
./install.sh nazwa1 nazwa2   # remote'y muszą już istnieć w `rclone config`; skrypt dopisuje do nich znacznik `gdrive_sync = true`
systemctl --user status rclone-gdrive@nazwa1
systemctl --user disable --now rclone-gdrive@nazwa1
```

## Ustawienia mountu

W [`rclone-gdrive@.service`](rclone-gdrive@.service): `--vfs-cache-max-size 10G`, `--vfs-cache-max-age 24h`, `--dir-cache-time 5m`, `--poll-interval 1m` (zmiany z Dysku widać po ok. minucie), `--drive-use-trash=true` oraz `--drive-export-formats desktop` (Dokumenty/Arkusze Google jako skróty otwierane w przeglądarce). Szablon ma numer wersji (`X-GdriveSync-Version` w pliku), zawsze taki sam jak wersja aplikacji w `Cargo.toml`; pilnuje tego test. Gdy zainstalowana kopia ma starszy numer albo żadnego, aplikacja (i `install.sh`) podmienia ją, a starą zostawia jako `rclone-gdrive@.service.bak` (kolejne aktualizacje nie nadpisują wcześniejszej kopii, tylko tworzą `.bak.1`, `.bak.2`…), więc Twoje ręczne zmiany można stamtąd przenieść. Kopia z aktualnym albo nowszym numerem (z nowszej wersji aplikacji) nigdy nie jest ruszana, więc dwie wersje aplikacji nie podmieniają jej sobie nawzajem, a dowiązanie symboliczne traktuję jako Twoją własną aranżację. Już działające usługi biorą nową definicję dopiero po restarcie. Wersję aplikacji i zainstalowanego szablonu pokazuje przycisk (i) w oknie. Cache rclone jest szukany tam, gdzie widzi go usługa: według środowiska menedżera systemd użytkownika (`systemctl --user show-environment`) w `$RCLONE_CACHE_DIR`, `$XDG_CACHE_HOME/rclone` albo `~/.cache/rclone`. rclone nazywa katalog konta `vfs/<konto>{skrót}`, gdzie skrót zależy od flag `--drive-*` w szablonie; aplikacja sprawdza wszystkie katalogi `<konto>` i `<konto>{…}`, więc pliki niewysłane przed zmianą flag też są widoczne. Jeśli dopiszesz do usługi własne `--cache-dir`, `Environment=` z `RCLONE_CACHE_DIR`, `HOME` lub `XDG_CACHE_HOME` albo `EnvironmentFile=`, aplikacja nie wie, gdzie szukać niewysłanych plików: kolejka ma wtedy stan nieznany, a usunięcie konta jest odmawiane (usuń je ręcznie). Po własnej zmianie pliku zainstaluj go ręcznie: skopiuj do `~/.config/systemd/user/`, `systemctl --user daemon-reload`, `systemctl --user restart 'rclone-gdrive@*'`).

Przed startem usługa odmontowuje martwy punkt montowania i usuwa stary socket po awarii. Bez tego restart po `kill -9` kończył się błędem.

## Bezpieczeństwo

- `rclone.conf` zawiera client secret i token (refresh token) jawnym tekstem, z prawami `600`. Każdy proces działający na Twoim koncie może go odczytać, więc ma pełny dostęp do Dysku (zakres `drive`). Zaszyfrowany plik `rclone.conf` (`RCLONE_ENCRYPT_V0:`) nie jest obsługiwany — aplikacja zgłasza błąd zamiast dopisywać do niego jawny tekst.
- Klucz globalny (Client ID i Client secret, bez tokenu) leży jawnym tekstem w `~/.config/gdrive-sync/settings`, też z prawami `600`.
- Na czas zmiany klucza konta jego poprzedni klucz i refresh token leżą w `~/.config/gdrive-sync/switch-<konto>` (prawa `600`). Plik znika, gdy zmiana się zakończy albo zostanie wycofana.
- Aplikacja zapisuje client secret bezpośrednio do pliku, a nie przez argumenty polecenia, żeby nie był widoczny w `ps`.
- Socket sterowania rclone działa bez uwierzytelniania, ale tylko w `$XDG_RUNTIME_DIR` (`0700`). Nigdy nie zamieniaj go na adres TCP: kto go zobaczy, może zarządzać plikami na Dysku.
- Aplikacja nie ma telemetrii ani aktualizacji i łączy się tylko z rclone/systemd na tym komputerze (rclone rozmawia z Google).

## Testy

```bash
cargo test
```

Testy: klient rc (odpowiedzi zwykłe i `chunked`, gniazdo Unix, mapowanie kolejki i ścieżek cache, fail-closed przy brakującej tablicy `queue`), parsowanie i zapis `rclone.conf`, walidacja nazw, stany usług systemd (w tym `auto-restart` jako błąd i `deactivating` jako zatrzymywanie), wykrywanie pytań i adresu logowania rclone, wykrywanie niewysłanych plików w cache (także w starych katalogach `<konto>{skrót}` przy działającej usłudze z atrapą socketu rc, przy częściowym braku plików w `vfsMeta` oraz stan nieznany przy własnym położeniu cache usługi), odmowa usunięcia remote'a bez znacznika, instalacja i wycofanie szablonu bez nadpisywania (także pozostawienie nowszej wersji) oraz testy `install.sh`, logowania, ponownego logowania, wycofania nieudanego logowania i usuwania z atrapami `rclone`, `fusermount3` i `systemctl`.

Sprawdzono ręcznie na prawdziwym systemd i rclone, z lokalnym katalogiem zamiast Google (ten przebieg dotyczył wersji sprzed poprawek z code review: znacznika kont, skanu cache dla zatrzymanych kont i instalacji szablonu tylko gdy go brak; po nich działają testy automatyczne, ale ręcznie na systemd nie powtórzono): start i restart usługi po `kill -9`, wznowienie kolejki po restarcie, lista plików z postępem w oknie, dodanie konta z atrapą logowania, usunięcie konta i wycofanie anulowanego logowania. Skan cache sprawdzono też na prawdziwym cache rclone 1.69.3: plik zapisany przez `rclone mount` z flagą backendu w linii poleceń i niewysłany (proces zabity) leży w `vfsMeta/<konto>{skrót}` i jest liczony jako czekający na wysłanie.

**Nie sprawdzono** z prawdziwym Dyskiem Google: logowania OAuth (adres, zgody, zapis tokenu), działania `--drive-export-formats desktop` i zachowania przy limitach API. Pierwsze podłączenie konta traktuj jako test.

## Rozwiązywanie problemów

- **Stan „błąd”, w logu `invalid_grant`**: token wygasł (tryb „Testowanie” = 7 dni). Kliknij „Zaloguj ponownie”.
- **Stan „błąd”, `Transport endpoint is not connected` lub `File exists`**: martwy punkt montowania. Usługa sama próbuje go odmontować przy starcie; ręcznie: `fusermount3 -uz ~/GoogleDrive/<konto>`.
- **Logi usługi**: `journalctl --user -u rclone-gdrive@<konto> -f`.
- **Pliki czekają w kolejce i nie znikają**: sprawdź stan i logi usługi; kolejka rusza dopiero, gdy konto działa.

## Licencja i repozytorium

MIT, zob. [LICENSE](LICENSE). Kod: https://github.com/Azumi0/gdrive-sync (ten sam adres pokazuje przycisk (i) w oknie, bierze go z `repository` w `Cargo.toml`).
