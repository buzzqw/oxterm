# Audit Oxterm — punti di miglioramento e ottimizzazione

Data inizio: 2026-12-12 · Branch: `master` · Versione: 1.1.49 (`Cargo.toml`)
Metodo: baseline automatica locale + 4 audit paralleli (headless/sicurezza,
GUI/PTY/remote, performance, build/CI/test) → fix verificati → ri-audit a loop
finché questo documento è vuoto di segnalazioni aperte.

## Baseline verificata (2026-12-12, pre-fix)

| Controllo | Comando | Esito |
|---|---|---|
| Formattazione | `cargo fmt --check` | OK |
| Lint | `cargo clippy --locked --all-targets` | OK, nessun warning |
| Test | `cargo test --locked` | OK (lib + suite in `tests/`, 0 failed) |
| Doc generata | `cargo run --locked --bin oxterm-docgen -- --check` | OK |
| `TODO/FIXME` nel codice | grep | nessuno reale (solo un commento su binding VTE mancante in `src/terminal.rs:749`) |

Dimensioni: ~73.900 righe Rust in `src/`+`tests/`; file maggiori:
`src/window.rs` (7775), `src/terminal.rs` (7060), `src/settings_dialog.rs` (3026),
`src/headless/connections.rs` (3012), `src/remote.rs` (2810).

## Segnalazioni

<!-- Formato: ID | Severità | File:line | Evidenza | Fix | Stato -->
<!-- Stato: aperta / in_corso / risolta (con commit) / non_applicabile (motivata) -->

### Area build/CI/script (audit completato, fix in corso)

| ID | Sev | Segnalazione | Stato |
|---|---|---|---|
| B1 | P2 | `versiona.sh:58-78` routing TLS silenzioso via MITM proxy locale 8088 senza opt-in | risolta: gate `OXTERM_USE_MITM_PROXY=1`, nessun probe/export di default (verificato con `versiona.sh --dry-run`) |
| B2 | P2 | `scripts/update-themes.py:31,73-77` tarball upstream non pinnato, `extractall` senza `filter=` (tar-slip) | risolta: `filter="data"` + pin a commit `fc1d21af…` (risolto via `git ls-remote`, non inventato) |
| B3 | P2 | `release.yml`/`latest.yml` senza clippy `-D warnings` né docgen `--check` (solo `ci.yml` li ha) | risolta: step aggiunti in `release.yml`, `latest.yml` (e `build.yml`) |
| B4 | P2 | Nessun `cargo audit`/`deny` in CI, nessun Dependabot; `Cargo.toml` senza `rust-version` | risolta: job audit+deny in `ci.yml`, `.github/dependabot.yml`, `deny.toml`, `rust-version` in `Cargo.toml` |
| B5 | P2 | Azioni GitHub/toolchain floating; `ci.yml` senza blocco `permissions:` | risolta: `permissions: contents: read` in `ci.yml`; azioni pinate a SHA completi verificati via `git ls-remote` (checkout v5, upload-artifact v4, audit-check v2.0.0 — il tag `@v2` inesistente introdotto dal fixer è stato corretto —, cargo-deny v2 peeled). `dtolnay/rust-toolchain@stable` resta floating di proposito: usa il nome del ref come toolchain, pinnarlo a SHA romperebbe la selezione |
| B6 | P2 | `ci.yml` e `build.yml` duplicati e già divergenti (test GUI più debole in `build.yml:40`) | risolta (sync a rischio minimo): `build.yml` pacchettizza un artefatto, non è un puro duplicato; allineati clippy/docgen e `--test connections` |
| B7 | P3 | `.githooks/pre-commit` senza docgen `--check` né test | risolta: aggiunto docgen `--check` fail-closed; `cargo test` omesso di proposito (troppo lento per un hook, commento nel file) |
| B8 | P3 | E2E `scripts/e2e/password-login.sh` e `bench-compare.sh` mai in CI; test GUI silenti senza `OXTERM_GUI_TESTS=1` | risolta (documentata): nota in `CONTRIBUTING.md` — run manuale pre-release obbligatorio per modifiche a connessioni/password; job CI pesante non aggiunto di proposito |
| B9 | P3 | `oxterm.sh`, hook post-commit/merge, `refresh-installed.sh`: solo `set -u`, fallback silenzioso a binario stale | risolta: `set -uo pipefail`, warning rumoroso su fallback stale, hook non-fatali con log stderr |
| B10 | P3 | `setup.sh:16,73-84` `$PREFIX` non validato interpolato in `sed` | risolta: validazione anticipata (reject di `\| & \` newline), testata live con exit 1 |

Verificati puliti dall'audit: binari `oxterm-*-linux-x86-64` in root sono untracked/gitignored;
`rm -rf` sempre quotati da `mktemp -d`; nessun `curl|sh`; `Cargo.lock` committato con `--locked` in CI.

### Area performance (audit completato, fix in corso)

| ID | Sev | Segnalazione | Stato |
|---|---|---|---|
| P1 | P1 | `headless/extensions.rs:281-317` `run_command`: deadlock con output >64KiB (pipe mai drenata prima di `try_wait`), lettura illimitata con `read_to_string` | risolta: drain su thread dal spawn (`drain_capped` 1MiB, eccesso scartato+errore mai troncamento silenzioso); test `seq 1 20000` ok, `seq 1 500000` errore pronto |
| P2 | P1 | `connections_ui.rs:398-430`: ogni reload (17 siti, tick 1s tunnel incl.) rilegge/re-parsa sincronicamente 3 file sul thread GTK; `ssh_config::load_hosts()` senza cache | risolta (parziale documentata): cache `(path,mtime,len)` su **tutti** i file+glob inclusi per `load_hosts()` con test; book/usage volutamente NON cachati (reload segue mutazioni immediate e deve vedere scritture di altri processi — commento nel codice), letture ora bounded. Riesaminare solo se il profiling mostra il parse del book come hotspot residuo |
| P3 | P2 | Drain illimitati duplicati (`commands.rs:36-40`, `remote_files.rs:491,498`, `ssh_config.rs:349`) e stdin CLI illimitato in `control.rs:127,368` (limite 8MiB verificato dopo l'allocazione) | risolta: helper condivisi `read_capped*`/`drain_capped` in `headless/commands.rs`, applicati a drain, `ssh -G`, stdin control (8MiB via `take` pre-allocazione); troncamento = errore |
| P4 | P2 | `headless/connections.rs:1569-1596` `merge()` O(n×m) con clone di ogni connessione a ogni reload (idem `import_into`) | risolta: HashSet costruiti una tantum, ordine/output invariati, test esistenti verdi |
| P5 | P2 | `agent_panel.rs:1573` reader sessione agente con `.lines()` illimitato (OOM da agente rogue; il probe ACP in `acp.rs:644` è già capato a 8MiB) | risolta: `take(MAX_JSON_LINE+1).read_line`, riga oversize = evento Error e fine sessione (come probe ACP) |
| P6 | P2 | `editor_panel.rs:482-500` carica interi file sincronicamente sul thread GTK senza cap | risolta: cap 20MiB su metadata + read cappata, errore via `Result` esistente (niente restructure a worker) |
| P7 | P2 | `notes_index.rs:73-118` re-read completo + rebuild FTS `DELETE`/`INSERT` a ogni reload pannello note, senza check mtime | risolta: refresh incrementale con side table `note_file_state` (schema v2 IF NOT EXISTS), file invariati saltati, modifiche lette cappate 8MiB in transazione, delete/unreadable gestiti; test dedicato |
| P8 | P2 | `tunnel_manager.rs:336-428` + `connections.rs:2067-2113`: rebuild/re-sort/clone di tutte le righe ogni secondo; `sort_by_key` ricalcola `to_lowercase` a ogni confronto; rewrite ListStore anche senza cambiamenti | risolta: `sort_by_cached_key`+HashSet/HashMap headless; refresh UI cachato per (generation, snapshot, query), al tick 1s si riscrive solo la colonna uptime |
| P9 | P2 | `connections_ui.rs:458-515` probe reachability sequenziali: N host × 2s (50 host offline ≈ 100s/sweep) | risolta: thread scoped max 8 concorrenti, stesso result set, stop-flag per chunk (NOTA: wedge `reach_busy` su hide-mid-probe = G5, fixer GUI) |
| P10 | P3 | `system_stats.rs:109-145` worker thread perpetuo (anche a UI nascosta) + lettura intero `/proc/stat` per usarne una riga | risolta (minimale): solo prima riga di `/proc/stat`; worker process-lifetime mantenuto con commento motivato (nessun path di stop esiste) |
| P11 | P3 | `settings.rs:521-524` `raw_data()` clona l'intero albero (~96 chiavi) a ogni Enter/per richiesta MCP per leggere 1-2 valori | risolta: accessor mirati in `settings.rs`; tutti i call site caldi sostituiti (terminal Enter, agent, window, control/MCP con mini-oggetto); resta 1 solo uso legittimo whole-tree nel salvataggio profilo |

Già corretti nel codice (non segnalazioni): `themes::all()` cachato `OnceLock`, regex trigger/expect compilate una volta al load,
framing broker/control cappato prima dell'allocazione (`framing.rs:12-26`), settings dialog con write batching.

### Area headless — sicurezza/correttezza (audit completato, fix in corso)

Nessun P0: nessun percorso remoto non autenticato in `src/headless/`; framing cappato prima
dell'allocazione (`framing.rs:55-71`), regex a tempo lineare, quoting shell corretto.
Diversi `unwrap/expect` in codice non-test sono invariant-safe (verificati, esclusi).

| ID | Sev | Segnalazione | Stato |
|---|---|---|---|
| H1 | P1 | `headless/desktop.rs:343-354` `one_time_password()`: su fallimento `/dev/urandom` la password VNC one-time è deterministica (`aaaaaaaa`), scritta nel passwd file remoto. Correlato: fallback debole in `connections.rs:1203-1215 new_id()` | risolta: `fill_random_bytes` (pattern `password.rs`, getrandom+retry urandom) + `one_time_password() -> Option<String>`; mai byte zero-filled; test dedicato. Caller `connections_ui.rs:1891` aggiornato con `.flatten()`. Resta: fallback `new_id()` in `connections.rs` (fase B) |
| H2 | P2 | `headless/extensions.rs:281-317` deadlock pipe >64KiB (= P1 performance); `kill()` solo sul figlio `sh`, non sul process group | risolta (= P1 + `process_group(0)`/killpg su timeout/errore) |
| H3 | P2 | Drain output figli illimitati (`commands.rs:36-42`, `remote_files.rs:488-501`, `ssh_config.rs:347-350`); `output_cancellable` senza timeout | risolta (= P3; nota: `run()` ha ora deadline 30s, `output_cancellable` resta a cancel esplicito per i transfer) |
| H4 | P2 | `remote_files::run()` senza deadline (cancel flag dummy mai settato) + `write_all` stdin prima dello spawn dei reader (deadlock su input grandi) | risolta: reader spawnati prima della scrittura stdin; deadline 30s in `wait_for_output` per `run()` (transfer invariati con cancel reale). Trade-off noto: batch delete ricorsivi enormi condividono i 30s |
| H5 | P2 | Path di cancel/timeout fanno `join()` incondizionato sui reader thread: hang infinito se un nipote `setsid` tiene aperta la pipe (`commands.rs:70-79`, `remote_files.rs:503-513`, `ssh_config.rs:361-368`) | risolta: dopo kill di gruppo i JoinHandle sono detachati (drop) su cancel/timeout in commands/remote_files/ssh_config/extensions; i success path joino ancora |
| H6 | P2 | Letture config illimitate e TOCTOU metadata→read (`connections.rs:1390,1527`, `workspaces.rs:190`, `bookmarks.rs:48`, `themes.rs:449-473` anche conteggio file illimitato, `ssh_config.rs:53`, `extensions.rs:82-97`, `triggers.rs:161-176`, `workspace.rs:83-94`); il pattern corretto esiste già in `settings.rs:91-105` | risolta per themes (1MiB/file, max 512 file ordinati, guard non-regular pre-open anti-FIFO), bookmarks (4MiB), workspaces (8MiB+count cap), workspace/triggers (TOCTOU→bounded): nuovo helper `persistence::read_bounded`/`read_bounded_string` con test. Residui chiusi: loader `connections.rs` bounded 16MiB/usage 4MiB e `ssh_config` bounded/include cachati (fixer performance), `extensions.rs` via R3 |
| H7 | P2 | `load_book`/`workspaces::load` senza validazione/cap: gruppo crafted `a/a/a/…` → ricorsione illimitata in `GroupBuilder` → stack overflow/abort; ammessi anche >`MAX_CONNECTIONS` entry | risolta per `workspaces::load` (byte+count cap, versione più nuova preservata, nessun campo ignoto rifiutato; struttura piatta, nessuna ricorsione gruppi). Risolta anche `load_book`/`GroupBuilder`: reject >5000 entry solo se non read-only (book più nuovi caricati), `GroupBuilder::insert` iterativo cap 16 segmenti; test `crafted_deep_groups_and_oversized_books_are_capped` |
| H8 | P3 | `remote_files::collect_tree` ricorsione/processi illimitati (delete ricorsiva): nessun cap di profondità/vocites | risolta: DFS iterativa, depth cap 64, entry cap 100k, errori puliti; ordine parent-before-descendant preservato |
| H9 | P3 | Helper esterni senza timeout: `askpass.rs:153-261` (`secret-tool` via `.status()/.output()/.wait()`) e probe viewer `<viewer> -help` a ogni `viewer()` in `desktop.rs:368-378` (anche da `command_preview`) | risolta: `run_bounded` 5s/cap 128KiB in `askpass.rs` (tutti e 4 i call site) + probe viewer bounded e cachato (`OnceLock<Mutex<HashMap>>`) in `desktop.rs` |
| H10 | P3 | Timeout/stop uccide solo il figlio diretto, non il process group (`extensions.rs:302`, `preconnect.rs:62-66`, `tunnels.rs:391-404` nonostante `setsid`): nipoti sopravvivono con effetti collaterali/porta forwarded | risolta per `tunnels.rs` (killpg TERM+grace+KILL, test sul nipote) ed `extensions.rs` (fixer performance); risolta anche `preconnect.rs` (setsid+killpg TERM/grace/KILL su entrambi i path di terminazione, test nipote) |
| H11 | P3 | `tunnels.rs:322-337` reader stderr con `.lines()` illimitato (una riga infinita = OOM nel thread reader) | risolta: `capped_line` ≤4KiB/riga con test; resto della riga scartato fino a newline |
| H12 | P3 | Scritture symlink-following per lock book (`connections.rs:1434-1444`, niente `O_NOFOLLOW`) e audit log (`agent.rs:385-404`); il pattern corretto esiste in `persistence.rs:41-65` | risolta per `agent.rs` (`O_NOFOLLOW`+`create+append`+0600, ELOOP propagato; test symlink). risolto anche il lock in `connections.rs` (R1) |
| H13 | P3 | `triggers::expand` O(n·4096): `out.chars().count()` riscansiona tutta l'output per ogni char | risolta: contatore incrementale + scan peekable, semantica preservata (test esistenti + assertion cap 4096) |
| H14 | P3 | Scan O(book×hosts) in `ssh_sync.rs:244-256` `diff` e `connections.rs:1576` `merge` (= P4 performance per la parte merge) | risolta per `ssh_sync.rs` (HashSet alias una tantum); parte `merge()` in `connections.rs` col fixer performance |
| H15 | P3 | `remote_files.rs:107-115` sort listing con `to_lowercase()` riallocato a ogni confronto → `sort_by_cached_key` | risolta: `sort_by_cached_key(Reverse(is_dir), lowercase)` |

### Review avversariale dei diff completati (loop 1) + residui

| ID | Sev | Segnalazione | Stato |
|---|---|---|---|
| F1 | HIGH | Job `audit` CI rotto: `rustsec/audit-check` richiede input `token` (required, nessun default) e `checks: write`; il workflow ha solo `contents: read` | risolta: `with: token: ${{ secrets.GITHUB_TOKEN }}` + permissions job-level `{contents: read, checks: write}` (verificato su action.yml allo SHA pinnato) |
| F2 | MED | `update-themes.py`: fallback `extractall` senza filtro su Python <3.12 reintroduce tar-slip in silenzio | risolta: fail-closed `sys.exit` su Python <3.12, sempre `filter="data"` |
| F3 | MED | `Cargo.toml` `rust-version = "1.97.1"`: floor MSRV alla patch esatta, più alto del necessario | risolta: `"1.97"` (granularità minor; vero MSRV minimo non verificato — resta più alto del necessario, noto limite) |
| F4 | MED | `askpass.rs`/`desktop.rs` bounded helpers non drenano le pipe in concorrenza: figlio >64KiB si blocca fino al deadline; stdin scritto prima di armare il deadline | risolta: riuso `commands::drain_capped` (stdout+stderr su thread reader), stdin su thread, deadline armato subito dopo spawn, join bounded; eccesso = errore esplicito; test flood 200KB su entrambi gli stream + secret grande verso figlio non-legente |
| F5 | MED-LOW | Path OTP `None`: il caller non salta davvero l'avvio server come documentato; passwd file vuoto/mismatch viewer garantito | risolta: `open_desktop_tab` aborta con status_message prima di tunnel/tab se OTP non generabile; doc allineata |
| F6 | LOW-MED | `cargo-deny` gira solo `check advisories`: sezioni licenses/bans/sources di `deny.toml` mai esercitate (falsa assurance) | risolta: verificato localmente con cargo-deny 0.22.3 scaricato — `deny.toml` originale non validava (`unlicensed` deprecato rimosso); allowlist corretta per le licenze reali (EUPL-1.2 proprio, LGPL-2.1-or-later sourceview, GPL-3.0 deprecato zoha-vte, Apache-2.0 WITH LLVM-exception target-lexicon); CI ora `command: check` completo, licenses/bans/sources verdi in locale. **Advisories restano rossi → vedi D1** |
| F7 | LOW | Pinning SHA incompleto: `dtolnay/rust-toolchain@stable` mutabile in 6 siti (verificare se pinnarlo rompe la selezione toolchain) | chiusa con evidenza: allo SHA master `toolchain` è required senza default (il **ref è il selettore**); pinnare a SHA romperebbe l'installazione. Resta `@stable` con commento esplicativo nei workflow |
| F8 | LOW | `tunnels.rs`: finestra pid-reuse tra reap del leader e `killpg` finale; esito `setsid()` ignorato | risolta: `setsid()` fallito = spawn error rumoroso; `signal_group` verifica `getpgid(pid)==pid` prima di TERM/KILL di gruppo |
| F9 | LOW | `update-themes.py`: `next(iterdir())` arbitrario su archivi multi-entry; download senza timeout/cap | risolta: assert exactly-one top dir, `urlopen(timeout=60)`, lettura chunked con cap 64MiB |
| F10 | LOW | `setup.sh`: PREFIX con `"`,`%`,spazio corrompe `Exec=` dei .desktop (autoinflitto, non bypass sed) | risolta per `"` e `%` (reject aggiunti, testati live exit 1); spazio resta ammesso (path con spazi quotati nelle installazioni, Exec non quotato resta un limite noto a bassa severità) |
| R1 | P3 | Residuo H12: lock book in `connections.rs` senza `O_NOFOLLOW` | risolta: `O_NOFOLLOW` su lock book (`connections.rs:1505`), ELOOP propagato; test symlink dedicato |
| R2 | P3 | Residuo H1: fallback debole `new_id()` in `connections.rs` (nanos^pid su fallimento urandom) | risolta: `fill_random_bytes` via `libc::getrandom` (retry EINTR) + urandom; fallback estremo solo se entrambi falliscono: nanos/pid in alto + contatore `AtomicU64` in basso (unicità in-process garantita, caveat documentato); formato id invariato |
| R3 | P2 | Residuo H6: loader config in `extensions.rs` metadata→read TOCTOU | risolta: `persistence::read_bounded_string` (cap esistente 1MiB); test oversize |

| D1 | HIGH | Advisory attivi nel `Cargo.lock` trovati eseguendo `cargo deny check advisories`: unsoundness `glib`, 3 vuln `serde_json`, CVE-2026-119375 in `libsqlite3-sys` (bundled SQLite via rusqlite 0.31). Il nuovo job audit CI sarebbe rosso finché non si aggiornano le dipendenze | risolta per 4/5: `serde_json` 1.0.151→1.0.157, rusqlite 0.31→0.41 (range in Cargo.toml) → `libsqlite3-sys` 0.39.1/SQLite 3.54.1, yanked cleanup. Adattamenti API rusqlite 0.41: `notes_index` COUNT via i64, `history` authorizer/progress_handler `&mut`+Result propagato. Residuo `glib` RUSTSEC-2024-0429: **non correggibile** nello stack GTK3 (fix in glib ≥0.20, tutta la stack pinna ^0.18) → ignore motivato in `deny.toml` (zero usi di VariantStrIter verificati con grep); `cargo deny check` completo verde (exit 0) |

Verificati OK dalla review: gate proxy `versiona.sh` (testato live unset/0/1/true), pin upstream temi e formato URL,
sintassi `command: check advisories` e SHA dei 4 pinned (fetched live), `setup.sh` reject set sed, `oxterm.sh`
pipefail/SIGPIPE, `refresh-installed.sh` sotto `set -e`, `fill_random_bytes`, semantica `triggers::expand`,
claim di subsunzione in `ssh_sync`, flatten `.then()` in `connections_ui`.

### Area GUI/terminal/remote (audit completato, fix in corso)

| ID | Sev | Segnalazione | Stato |
|---|---|---|---|
| G1 | P2 | `remote.rs:473-499` startup broker: loop sleep fino a ~840ms **sul thread GTK** a ogni creazione tab (×N session restore) | risolta (parziale documentata): deadline hard ~50ms con poll 1ms + check `finished_cleanly` (`remote.rs:481-510`); wait asincrona vera richiede stato 'connecting' del terminale, rinviata con commento nel codice |
| G2 | P2 | `remote.rs:123-128,93-102` query sincrone al broker sul thread GTK a ogni keystroke (echo, 250ms) e fino a 5s su update/signal; `remote_status()` idem in control/palette | risolta: cache echo TTL asimmetrica (true 100ms/false 250ms, direzione sicura) + timeout 50ms per update_*/signal (`control_request_with_timeout`) |
| G3 | P2 | `terminal.rs:3663-3750` probe remote-stats via `ssh .output()` senza deadline totale; `remote_stats_pending` si blocca per sempre se il worker appende | risolta: `probe_output` con deadline 10s (kill+reap+join reader) sui 3 siti ssh; timeout = `None`→completion sempre postata, pending sempre cleared |
| G4 | P2 | `terminal.rs:2509-2524` `adopt_osc133_fifo` sovrascrive fd/path senza rimuovere watch/close/unlink del vecchio: eventi OSC 133 persi con `osc133=true`, leak fd+file a ogni attach/move | risolta: rimuove source GLib, chiude fd, unlink FIFO vecchio (salvo handed_over/background_kept) prima dello store |
| G5 | P2 | `connections_ui.rs:463,490-519` nascondere il pannello mid-probe lascia `reach_busy=true` per sempre: probe e timer 60s morti | risolta: worker `break` su stop + completion sempre postata; `finish_reachability_probe` resetta `reach_busy` per primo |
| G6 | P2 | `main.rs:90-100` `Sendable<T>` con `Sync` blanket su `Rc<RefCell<_>>`: data race sul refcount possibile (UB latente, nessun call site live) | risolta: rimosso `impl Sync`, resta `Send`; nessun call site da adattare (tutti spostano il wrapper, compile-verified) |
| G7 | P3 | `terminal.rs:723` `open_pty_slave` senza `O_CLOEXEC`; `remote.rs:591-592` `F_DUPFD` invece di `F_DUPFD_CLOEXEC`: fd PTY ereditati da figli concorrenti, EOF/HUP mai raggiunti | risolta: `O_CLOEXEC` + `F_DUPFD_CLOEXEC` (dup2 pre_exec inalterato) |
| G8 | P3 | `terminal.rs:2920-2946` `set_expect_rules` sovrascrive l'handler senza disconnect: watcher duplicati, possibili comandi expect duplicati (latente) | risolta: disconnect del vecchio handler prima dello store |
| G9 | P3 | `file_browser.rs:157-180` transfer di edit remota ignorano il cancel token (fresh `AtomicBool::new(false)`): chiudere il browser non ferma il worker | risolta: `cancel: Arc<AtomicBool>` in `Job::EditDownload/EditUpload`, token condiviso ai due call site |
| G10 | P3 | `agent_panel.rs:1295-1299` transcript view `GtkTextBuffer` senza trimming: bypassa il cap 300k del transcript salvato, crescita illimitata | risolta: trim frontale a 250k oltre i 300k char post-insert, iterator freschi |
| G11 | P3 | `window.rs:4862-4866` `move_pane_here` leak del FIFO fd quando il tab si chiude mid-handover (branch di successo) | risolta: close fd nel branch Ok quando il tab target è già andato |
| G12 | P3 | `terminal.rs:4621-4625` selezione intera materializzata per contare i caratteri a ogni evento; `:2990-3004` eventi costruiti (JSON+timestamp) anche con zero subscriber | risolta: early-return con 0 subscriber (`subscriber_count()==0`) nel publish e skip del count selezione senza subscriber |
| G13 | P3 | `agent_panel.rs:124-129` `Session::drop` con `wait()` illimitato sul main thread a ogni teardown | risolta: reap in thread detached (pattern broker), `child: Option<Child>` |
| G14 | P3 | `window.rs:1564-1669` vs `:6331-6470` logica stats duplicata quasi verbatim nei due tipi di finestra (già divergenti nel check terminale attivo) | chiusa come follow-up documentato: la logica ssh è già condivisa in `TerminalBox::collect_remote_stats` (fix G3 unico per entrambe); resta duplicato solo lo scaffolding timer/refresh in `window.rs` — refactor rinviato, rischio medio senza beneficio immediato |

Verificati puliti: broker poll loop/stall guard e self-pipe SIGWINCH, disconnect degli handler settings in entrambe le finestre, timer stats/autosave rimossi alla chiusura, thread control server con timeout, draw handler che non clonano.

### Audit loop-2 — aree headless non coperte al loop 1

| ID | Sev | Segnalazione | Stato |
|---|---|---|---|
| L1 | P2 | `desktop.rs:135-142,156-157` VNC display da config senza range-check: `:60000` → overflow u16 (panic debug / porta wrappata release) | risolta: clamp `MAX_VNC_DISPLAY=999` + `checked_add` porta; test `:60000`→6899, `:3` invariato |
| L2 | P2 | `expect.rs:65-74` watcher usa il **primo** match: un prompt ripetuto identico più in basso non riattiva mai la regola (test a `expect.rs:112` consacra il bug) | risolta: `find_iter().last()` + chiave sul prefisso fino all'ultimo match; prompt invariato a fine schermo resta soppresso, ripetuto più in basso riattiva; test aggiornati/aggiunti |
| L3 | P2 | `sync.rs:90-100,119` file divergenti auto-selezionati per overwrite in base a mtime; mtime ignoto = 0 (epoch) forza la direzione | risolta: size divergenti → sempre Conflict; mtime 0 da un solo lato → Conflict; comportamento equal-size preservato; test aggiornati (giustificati) |
| L4 | P2 | `totp.rs:408-430` decoder Base32 accetta segreti troncati/corrotti (lunghezze invalide mod8, pad bits non-zero) → codici sempre sbagliati senza errore | risolta: reject leftover count {5,6,7} e bits non-zero; vettori canonici invariati (cross-check Python base32) |
| L5 | P2 | `connection_import.rs` entry importate (JSON/book estero) conservano `identity_file`: chiave locale offerta all'host dell'entry via `ssh -i` | risolta: strip in importer JSON/full-entry + defence-in-depth in merge per non-Alias; importer OpenSSH intatto (fonte `~/.ssh/config` dell'utente) |
| L6 | P3 | `vi.rs:271-283,313-318` text object interno su virgolette/vuote `""`,`()` copia il delimitatore di chiusura invece di niente | risolta: inner-vuoti → None, `chars_slice` con range invertito → ""; outer invariati |
| L7 | P3 | `osc133.rs:108-112` overflow buffer: resync a metà riga, il suffisso della riga overlong può inventare eventi (es. falso `D0`) | risolta: stato `discarding` fino al prossimo `\n` cross-chunk, linee complete pre-overflow nel batch preservate; test conformance aggiornato di conseguenza (vedi sotto) |
| L8 | P3 | `git_status.rs:129-131,78-82` rename staged/unmerged conteggiati come changed (XY ignorato in `2 `/`u `); label detached `(detached from …)` non riconosciuta | risolta: `count_xy` condiviso per `1 `/`2 `/`u `; detached via `starts_with("(detached")` |
| L9 | P3 | `reachability.rs:45-63` timeout moltiplicato per numero di indirizzi; DNS bloccante senza deadline | risolta: deadline unica end-to-end (DNS su thread detached con `recv_timeout`, ogni connect col tempo residuo); test helper puro |
| L10 | P3 | `monitor.rs:116-127` mount point con spazi troncati (`fields[5]` invece di `fields[5..].join(" ")`) | risolta: `fields[5..].join(" ")`; test `/media/user/My Disk` |
| L11 | P3 | `connection_uri.rs:195-230` nessun stripping `#fragment`, nessuna percent-decode (userinfo/host/path/options grezzi) | risolta: strip fragment prima del `?`; `percent_decode` applicata **dopo** gli split strutturali (userinfo raw `:` resta errore password); test dedicati |
| L12 | P3 | `paths.rs:39,60-82` dir socket SSH `/tmp/oxterm-<uid>` segue symlink pre-piantati (metadata/is_dir follow) | risolta: `symlink_metadata` sulla foglia, symlink rigettato (fallback al candidato successivo); check uid/0700 sulla dir reale; test dedicati |

File loop-2 verificati senza finding alla soglia: diagnostics, decode, events, framing, jobs, mcp, cli,
control_cli, acp, text, file_uri. `notify.rs` non è shell-injectable (argv separati); solo una nit cosmetica su title/body per exit_code None, non conteggiata.

### Audit loop-3 — pannelli GUI residui + bin/history/notes_index

| ID | Sev | Segnalazione | Stato |
|---|---|---|---|
| T1 | Med | `monitor_panel.rs:120-155` thread di polling leaked per sempre a finestra distrutta (pause solo su hide del dock, mai su destroy; loop continua anche con UI morta) | risolta: break a loop-top e negli slice di sleep quando `worker_ui.upgrade()` è None (≤100ms) |
| T2 | Low-Med | `log_viewer_panel.rs:259-285` Refresh spam: stop flag condiviso riattiva i load precedenti, generazione non ricontrollata nel loop file (fino a 40 tail SSH per load duplicato) | risolta: Arc<AtomicBool> fresco per load + predicato is_stale (flag o generation) ricontrollato prima di ogni ssh_run nel loop |
| T3 | Med | `transfer_queue_ui.rs:186-231` Resume race: cancel Arc riusato tra run → transfer duplicati concorrenti sullo stesso job, `worker_done` stale completa il nuovo run | risolta: cancel fresco + run_generation per spawn; completion stale scartata in worker_done |
| T4 | Med | `import_sync_ui.rs:84,207` `read_to_string` illimitato sul thread GTK (file scelto dall'utente / `~/.ssh/config`), bypassa gli helper bounded esistenti | risolta: `read_bounded_string` 16MiB import / cap ssh_config esistente (8MiB via MAX_STREAM_BYTES), stessi percorsi di errore |
| T5 | Low | `profiles.rs:143`, `session.rs:231,130` letture illimitate di profile/session (session caricata allo startup sul thread GTK) | risolta: `read_bounded_string` 1MiB su load_profile/load_session/export_session; semantica NotFound verificata invariata |
| T6 | Low | `transfer_queue_ui.rs:120-142` listener `subscribe` mai rimossi: Vec cresce a ogni apertura del file browser | risolta: subscribe ritorna id, nuovo `unsubscribe(id)`; caller file_browser cablato (id catturato, unsubscribe nel destroy handler) — applicato dall'agente principale |
| U1 | Med | `notes_index.rs` upgrade v1→v2: note cancellate prima del primo refresh v2 restano orfane in `note_entries` per sempre (deleted derivato solo da `note_file_state`) | risolta: `known_names` = state ∪ DISTINCT note; test DB v1-shaped con ghost pruned |
| U2 | Low | `notes_index.rs:111` fallimento `read_dir` trattato come directory vuota → wipe dell'indice in transazione | risolta: NotFound→vuoto intenzionale, altri errori propagati pre-transazione; test ENOTDIR |
| U3 | Low | `notes_index.rs:289` LIKE del filtro tag senza `ESCAPE '\'` (escape_like inefficace: tag `a_b` matcha `aXb`) | risolta: `ESCAPE '\'` aggiunto, allineato a run_like; test discriminazione a_b/aXb |
| U4 | Low | `history.rs` `sql_search`: cella singola gigante (`randomblob(1e9)`) bypassa deadline e row-cap (progress handler non scatta dentro una C call) | risolta: core estratto in `sql_search_on`, deny randomblob/zeroblob via authorizer, cap 1MiB per cella via `get_ref` prima della copia; test dedicati |
| U5 | Low | `bin/oxterm-askpass.rs:86-99` SIGINT/SIGTERM/SIGHUP durante prompt nascosto: ECHO resta off nel terminale | risolta: handler sigaction (tcsetattr termios salvato + SIG_DFL + reraise) installato appena prima di spegnere ECHO; verificato manualmente sotto PTY (SIGTERM → ECHO ripristinato, exit by-signal) |
| U6 | Low | `bin/oxterm-askpass.rs:22` `env::args()` panica su prompt non-UTF8 controllato dal server SSH | risolta: `args_os()` + `to_string_lossy`; prompt UTF-8 invariati |

File loop-3 verificati puliti: settings_dialog, notes (GUI), notes_panel/ui, workspace_ui, workspaces_ui,
editor_ui, connection_uri_ui, connections_form, status_bar, icons, logging, bin broker/docgen, lib.rs,
extensions.rs, settings.rs (accessor), build.rs.

## Registro loop

- Loop 0 (baseline): nessuna segnalazione automatica; audit manuale in corso.
- Loop 1: audit 4 aree (B/P/H/G, 10+11+15+14 finding) → fix → review avversariale (F1–F10) + residui (R1–R3).
- Loop 2: audit aree scoperte (L1–L12) → fix completati.
- Loop 3 (review avversariale + dipendenze): F1–F10/R1–R3 chiuse; D1: advisory lockfile risolti 4/5, glib ignorato con motivazione (stack GTK3).
- Loop 4: audit residui (T1–T6, U1–U6) → fix completati. Nessuna segnalazione aperta al giro successivo.

## Verifica finale (post-fix, eseguita dall'agente principale)

| Controllo | Esito |
|---|---|
| `cargo fmt --check` | OK |
| `cargo clippy --locked --all-targets -- -D warnings` | OK |
| `cargo test --locked` | OK — 385 lib + 99 bin (2 ignored) + suite integrazione, 0 failed (riverificato dopo loop 4) |
| `cargo run --locked --bin oxterm-docgen -- --check` | OK |
| `cargo deny check` (0.22.3, config repo) | OK — advisories/bans/licenses/sources tutti ok |
| `xvfb-run -a ./scripts/smoke-gui.sh` | OK |
| `xvfb-run -a ./scripts/smoke-connections.sh` | OK |

## Residui noti accettati (non sono segnalazioni aperte)

- `glib` RUSTSEC-2024-0429 ignorato in `deny.toml` con motivazione (nessuna release patchata per GTK3; API vulnerabile inutilizzata).
- G1: ready-wait broker sincrono ma bounded a ~50ms; wait asincrona vera richiede stato 'connecting' (rinviata).
- G14: scaffolding timer stats duplicato in `window.rs` (logica ssh già condivisa); refactor rinviato.
- P2: book/usage connessioni non cachati di proposito (correttezza vs scritture esterne), letture bounded.
- F3: `rust-version = "1.97"` è un floor dichiarato, non il minimo verificato.
- F7: `dtolnay/rust-toolchain@stable` floating di proposito (il ref seleziona la toolchain).

## Benchmark post-audit (A/B pre `e266d32` vs post `1daba0a`, stessa sessione)

Metodo: build release del codice pre-audit in worktree separato; `bench-core`,
`bench-startup.sh` (ordine pre/cur/cur/pre) e `bench-compare.sh` (controllo
xfce4-terminal + round a ordine inverso) in ambiente Xvfb identico per entrambi
i lati. `close_ms` non misurabile in Xvfb (nessun WM, fallisce per tutti i
terminali).

- **Nessuna regressione >10% consistente** su metriche GUI/throughput/RSS:
  ogni delta >10% al round 1 (drain, chunks, resize_cpu) o si muove identico
  nel controllo xfce4 o inverte segno al round 2 → drift d'ambiente.
  Esempi: `drain_ms` 83→100ms al round 1 ma 52 vs 56ms (cur migliore) al
  round 2; `startup_ms` +5,5% poi −16%.
- **RSS piatta**: `idle_rss` +0,2%/+0,6%, `peak_rss` +0,3%/+0,4%,
  `tabs_rss` +0,2%, `gui_rss` −6,6% (range non sovrapposti, miglioramento).
  I valori RSS più alti delle baseline storiche sono effetto dell'ambiente
  Xvfb (anche xfce4 +65% vs la sua baseline), non dei fix.
- **Binario**: 8.043.264 → 8.209.920 byte (+2,1%, rusqlite 0.41 incluso).
- **Unica micro-regressione reale**: `settings_document_ns` +18,7%
  (11→13 µs/op, range non sovrapposti su 3-vs-3 run) e `defaults_ns` +6,8% —
  path di load delle impostazioni, costo assoluto ~2 µs/op, invisibile allo
  startup (`settings_ms` invariato/veloce, `gui_ready` +3,5ms = rumore).
- **Miglioramenti misurati vs baseline storiche** (ambienti diversi, indicativo):
  `chunks_ms` 319→167, `resize_ms` 138→69, `drain_plain_ms` 81→55.

Decisione baseline: **nessuna baseline aggiornata**. `bench/compare-baseline.txt`
e `bench/startup-baseline.txt` restano quelle registrate su display reale
(provenienza diversa da Xvfb); `bench-core` è sotto baseline su tutte le
metriche (`--check` verde, tolleranza 5×) e resta un guardrail valido.
