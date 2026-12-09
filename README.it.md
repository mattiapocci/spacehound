# spacehound

[English](README.md)

Trova cosa si mangia il tuo disco. Analizzatore dello spazio disco con interfaccia web, stile **WinDirStat + Everything**:
indicizza il disco una volta e da lì navighi, cerchi e cancelli in modo istantaneo. Un solo binario, nessuna dipendenza a
runtime. È il successore in Rust di DiskWatch.

![spacehound](docs/screenshot.png)

## Installazione

```bash
cargo install spacehound          # da crates.io
cargo binstall spacehound         # binario precompilato
```

Oppure scarica `spacehound-<target>.tar.gz` (x86_64 / aarch64, Linux musl) dalla pagina
[Releases](https://github.com/mattiapocci/spacehound/releases), verificalo con `SHA256SUMS` (`sha256sum -c --ignore-missing SHA256SUMS`) e metti il binario
`spacehound` in un punto del tuo `PATH`.

Poi avvialo:

```bash
spacehound                 # serve su http://127.0.0.1:8765 (stampa il link con il token)
spacehound --root /home --port 9000
spacehound url             # stampa il link (o i link) dell'installazione
spacehound version
```

Opzioni del server: `--root` (default `/`), `--host` (default `127.0.0.1`), `--iface <nome>` (ascolta sull'IPv4 di
un'interfaccia, es. `eth1`), `--port` (default `8765`), `--rescan-every <ore>`, `--rescan`, `--new-token`,
`--file-manager <cmd>`.

## `spacehound setup`

```bash
spacehound setup
```

Lancialo **come utente normale, senza sudo**: chiede la password solo quando serve. Una procedura guidata ti chiede:

| Domanda | Default | Note |
|---|---|---|
| Cartella da indicizzare | `/` | resta sullo stesso filesystem, salta /proc, /sys, snap, tmpfs |
| Permessi | utente | con *root* vede anche /root, /var/lib/docker... |
| Esposizione | solo locale | oppure **una interfaccia** (es. `eth1` verso Windows) o tutte |
| Porta | 8765 | |
| Avvio | servizio systemd | parte da solo; oppure manuale con il comando `spacehound` |
| Riscansione automatica | mai | 6h / 24h |

Alla fine stampa il link da aprire, del tipo `http://IP:8765/?t=TOKEN`. Rilancia `spacehound setup` per un menu:
rivedere il link, cambiare configurazione, avviare o fermare il servizio, leggere i log, rigenerare il token, aggiornare o
disinstallare. Se trova un'installazione di DiskWatch, il menu propone di migrare. In modalità root il servizio esegue solo
`/usr/local/lib/spacehound/spacehound` (o un binario già in `/usr/bin` o `/usr/local/bin`), mai un percorso scrivibile
dall'utente.

## Cosa fa

- **Esplora**: treemap a blocchi della cartella corrente più una tabella ordinata per spazio reale su disco.
- **Cerca**: ricerca istantanea su tutto l'indice.
- **File più grandi**: su tutto il disco o solo nella cartella corrente.
- **Estensioni**: quanto spazio occupa ogni tipo di file.
- **Suggerimenti**: cache, cestino, apt, journal, snap, docker, pip/npm/go, wordlists..., con il comando per pulirli.
- Pulsanti per ogni elemento: apri la cartella in Thunar (o `xdg-open`, o `--file-manager <cmd>`), zip al volo (senza
  file temporanei, quindi funziona anche a disco pieno), scarica il file originale, elimina.
- Selezione multipla e cancellazione in blocco. L'indice si aggiorna da solo dopo ogni cancellazione.

### Sintassi di ricerca

- più parole: devono comparire tutte nel nome;
- `ext:iso,ova` per estensione;
- `>500M` e `<1K` per dimensione;
- un termine con `/` filtra sul percorso.

Esempio: `backup ext:iso,ova >1G`.

## Sicurezza

- Ogni richiesta richiede un **token**, che è nel link. Chi ha il link può cancellare file: non condividerlo.
  Rigeneralo con `--new-token` o dal menu di setup.
- La cancellazione è **definitiva** (non passa dal cestino, altrimenti lo spazio non si libererebbe) e chiede sempre
  conferma. Un elenco di cartelle di sistema (`/usr`, `/etc`, `/var/lib/dpkg`, la tua home, ogni `/home/*`, la radice
  indicizzata, ...) non può essere cancellato: la protezione vale esattamente per quelle cartelle, **non per il loro
  contenuto** (un file dentro `/etc` si può cancellare).
- La connessione è **HTTP in chiaro (senza TLS)**: esponilo solo su reti fidate, cioè la rete host-only o NAT della VM.
  **Mai sulle interfacce VPN** (`tun*`, `tap*`, `wg*`, `ppp*`, `vpn*`): il setup lo segnala.
- In modalità root il servizio lavora su `~/.cache/spacehound` solo con i permessi **del tuo utente** (mai con quelli
  di root) e si rifiuta di partire se quella cartella è un link simbolico o non è tua.
- L'indirizzo predefinito è `127.0.0.1`. Per l'accesso remoto preferisci un tunnel ssh:
  `ssh -L 8765:127.0.0.1:8765 host`.

## Problemi comuni

| Sintomo | Causa |
|---|---|
| *connection refused* da un altro computer | servizio fermo, oppure in ascolto solo su 127.0.0.1 -> menu "Stato" |
| timeout da un altro computer | firewall (host o VM), oppure IP sbagliato |
| avviso "N non leggibili" | servono permessi root -> `spacehound setup` e scegli *root* |
| il file manager non si apre | `sudo apt install thunar`, oppure `--file-manager <cmd>`; la sessione grafica deve essere raggiungibile |
| L'IP di eth1 è cambiato (DHCP) | menu di setup -> riavvia |
| il servizio root termina con "`~/.cache/spacehound`: is a symlink" / "owned by uid ..." | rendila una cartella normale di tua proprietà: `rm -rf ~/.cache/spacehound` (l'indice viene ricreato) |

## File

| Cosa | Dove |
|---|---|
| Indice, token, log | `~/.cache/spacehound/` (`index.db`, `index.db.new`, `token` 0600, `server.log`), oppure `$SPACEHOUND_DATA_DIR`; circa 100-150 MB per milione di file |
| Configurazione | `~/.config/spacehound/install.conf` |
| Servizio | `~/.config/systemd/user/spacehound.service` (modalità root: `/etc/systemd/system/spacehound.service`) |
| Binario in modalità root | `/usr/local/lib/spacehound/spacehound` |

Thunar e systemd sono opzionali. L'interfaccia è bilingue (selettore EN/IT).

## Limiti noti

- I nomi di file non validi in UTF-8 sono mostrati con escape (`\xNN`); per queste voci download, cancellazione e
  "apri cartella" non sono supportati.
- Nessun timeout su header HTTP o connessioni inattive: un download zip bloccato occupa un thread. Esponilo solo su reti
  fidate.
- La scansione tiene in memoria l'intero albero finché non lo scrive nell'indice: circa 150-300 byte per file o cartella
  (la scansione di `/usr`, ~670.000 voci, ha avuto un picco di ~120 MB), quindi servono 2-3 GB di RAM per 10 milioni di
  file.

## Licenza

MIT OR Apache-2.0, vedi `LICENSE-MIT` e `LICENSE-APACHE`.
