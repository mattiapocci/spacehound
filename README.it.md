# spacehound

[English](README.md)

Trova cosa si mangia il tuo disco. Analizzatore dello spazio disco con interfaccia web, stile **WinDirStat + Everything**:
indicizza il disco una volta e da lì navighi, cerchi e cancelli in modo istantaneo. Un solo binario, nessuna dipendenza a
runtime.

![spacehound](docs/screenshot.png)

## Installazione

Scegli **uno** di questi quattro modi, poi lancia `spacehound setup` (vedi sotto).

1. **Binario precompilato con cargo-binstall** (binario statico, installato in pochi secondi, nessun compilatore):

   ```bash
   cargo binstall spacehound
   ```

   Serve [cargo-binstall](https://github.com/cargo-bins/cargo-binstall) (`cargo install cargo-binstall`, oppure il suo
   installer in una riga).

2. **Compilazione dai sorgenti con cargo**:

   ```bash
   cargo install --locked spacehound
   ```

   `--locked` usa le versioni delle dipendenze con cui spacehound è stato provato; senza, cargo prende le più recenti,
   alcune delle quali richiedono un Rust più nuovo della 1.85.

   Prerequisiti:
   - Rust **1.85 o successivo**: da [rustup](https://rustup.rs) (consigliato) o dal pacchetto `cargo` della tua
     distribuzione (controlla con `cargo --version`);
   - un **compilatore C**, perché SQLite viene compilato dentro: `sudo apt install build-essential` (Debian / Ubuntu /
     Kali), `sudo dnf install gcc` (Fedora), `sudo pacman -S base-devel` (Arch).

   Il binario finisce in `~/.cargo/bin`, che deve essere nel `PATH` (rustup lo configura da solo; altrimenti aggiungi
   `export PATH="$HOME/.cargo/bin:$PATH"` a `~/.bashrc` o `~/.zshrc` e apri un nuovo terminale).

3. **Pacchetto Debian / Ubuntu / Kali (.deb)** da [GitHub Releases](https://github.com/mattiapocci/spacehound/releases)
   (amd64 e arm64; binario statico, nessuna dipendenza, nessun servizio viene avviato):

   ```bash
   cd "$(mktemp -d)"
   A=amd64                              # oppure arm64
   curl -LO https://github.com/mattiapocci/spacehound/releases/latest/download/SHA256SUMS
   V=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/mattiapocci/spacehound/releases/latest)
   V=${V##*/v}
   curl -LO https://github.com/mattiapocci/spacehound/releases/latest/download/spacehound_${V}-1_$A.deb
   sha256sum -c --ignore-missing SHA256SUMS && sudo apt install ./spacehound_${V}-1_$A.deb
   ```

   Poi lancia `spacehound setup`. Per aggiornare installa il `.deb` più recente allo stesso modo
   (`sudo apt install ./spacehound_*.deb`); la voce «Aggiorna il binario installato» del setup te lo ricorda quando il
   binario è `/usr/bin/spacehound`.

4. **Archivio precompilato da [GitHub Releases](https://github.com/mattiapocci/spacehound/releases)** (binari Linux
   statici per x86_64 e aarch64): scarica, verifica e installa in `~/.local/bin`:

   ```bash
   T=x86_64-unknown-linux-musl          # oppure aarch64-unknown-linux-musl
   cd "$(mktemp -d)"
   curl -LO https://github.com/mattiapocci/spacehound/releases/latest/download/spacehound-$T.tar.gz
   curl -LO https://github.com/mattiapocci/spacehound/releases/latest/download/SHA256SUMS
   sha256sum -c --ignore-missing SHA256SUMS && tar xzf spacehound-$T.tar.gz \
     && install -Dm755 spacehound ~/.local/bin/spacehound
   ```

   `~/.local/bin` deve essere nel `PATH` (nella maggior parte delle distribuzioni lo è quando la cartella esiste: esci e
   rientra).

Poi configuralo (servizio, esposizione, permessi) con il setup guidato:

```bash
spacehound setup
```

Oppure avvia il server a mano:

```bash
spacehound                 # serve su http://127.0.0.1:8765 (stampa il link con il token)
spacehound --iface eth1    # serve su https://<ogni IPv4 di eth1>:8765 (certificato da una CA locale)
spacehound --root /home --port 9000
spacehound url             # stampa il link (o i link) dell'installazione
spacehound version
```

Opzioni del server: `--root` (default `/`), `--host` (default `127.0.0.1`), `--iface <nome>` (ascolta su **ogni**
indirizzo IPv4 di un'interfaccia, es. `eth1`: un link per indirizzo), `--port` (default `8765`), `--tls auto|on|off`
(default `auto`: HTTPS tranne quando ascolta solo su loopback, vedi [HTTPS](#https)), `--rescan-every <ore>`,
`--rescan`, `--new-token`, `--file-manager <cmd>`.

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

Alla fine stampa il link da aprire: `http://127.0.0.1:8765/?t=TOKEN` se solo locale, `https://IP:8765/?t=TOKEN` più
l'impronta del certificato se esposto in rete. La scelta dell'interfaccia mostra ogni interfaccia una volta sola con tutti
i suoi IPv4. Rilancia `spacehound setup` per un menu: rivedere il link, cambiare configurazione, avviare o fermare il
servizio, leggere i log, rigenerare il token, aggiornare o disinstallare. In modalità root il servizio esegue solo
`/usr/local/lib/spacehound/spacehound` (o un binario già in `/usr/bin` o `/usr/local/bin`), mai un percorso scrivibile
dall'utente.

## Cosa fa

- **Esplora**: treemap a blocchi della cartella corrente più una tabella ordinata per spazio reale su disco.
- **Cerca**: ricerca istantanea su tutto l'indice.
- **File più grandi**: su tutto il disco o solo nella cartella corrente.
- **Estensioni**: quanto spazio occupa ogni tipo di file.
- **Suggerimenti**: cache, cestino, apt, journal, snap, docker, pip/npm/go, wordlists..., con il comando per pulirli.
  Per i comandi che svuotano solo una cache che si ricrea quando serve, un pulsante **▶** lo esegue per te (dopo una
  conferma che mostra il comando esatto e l'utente con cui gira), poi mostra l'esito, lo spazio liberato e l'output.
- Pulsanti per ogni elemento: apri la cartella in Thunar (o `xdg-open`, o `--file-manager <cmd>`), zip al volo (senza
  file temporanei, quindi funziona anche a disco pieno), **zip in…** (scegli dove salvarlo), scarica il file originale,
  elimina.
- Selezione multipla e cancellazione in blocco. L'indice si aggiorna da solo dopo ogni cancellazione.

### Azioni di pulizia ▶

I comandi sono un elenco fisso dentro spacehound (il browser indica solo quale suggerimento; nessun testo di comando
viene mai inviato):

| Suggerimento | Comando | Eseguito come |
|---|---|---|
| Cache build Go | `go clean -cache` | il tuo utente |
| Moduli Go | `go clean -modcache` | il tuo utente |
| Cache pip | `pip cache purge` (o `pip3`) | il tuo utente |
| Cache npm | `npm cache clean --force` | il tuo utente |
| Cestino | `gio trash --empty` | il tuo utente |
| Pacchetti .deb scaricati | `apt-get clean` | root |
| Log systemd | `journalctl --vacuum-size=100M` | root |

I comandi che cancellerebbero dati (immagini e volumi docker/podman, snap, database, wordlists, Download...) restano
suggerimenti da lanciare a mano. I comandi "root" sono disponibili solo se spacehound gira come root (setup -> *root*) e
vengono presi solo da `/usr/sbin`, `/usr/bin`, `/sbin`, `/bin`; in modalità root i comandi "del tuo utente" passano da
`runuser -u <te>`. Un comando alla volta, al massimo 10 minuti. Il comando non aggiorna l'indice: **Riscansiona** per
le dimensioni esatte.

### zip in…

**zip in…** apre la finestra *Salva con nome* del browser e scrive lo ZIP direttamente nel file scelto. I browser offrono
quella finestra (`showSaveFilePicker`) solo in Chrome / Edge e solo su una pagina sicura: HTTPS (il default quando
spacehound è esposto in rete) oppure `localhost` / `127.0.0.1` (es. con `ssh -L`). Altrove (Firefox, o `--tls off` in
rete) il pulsante ripiega sul download normale, salvato dove decide il browser; attivando *Chiedi dove salvare ogni file*
nelle impostazioni del browser la richiesta compare per ogni download. In breve: **la finestra di salvataggio richiede
la pagina `https://`** (o localhost); su un indirizzo LAN in `http://` semplice ottieni sempre il download normale.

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
- In rete la connessione è **HTTPS con un certificato della CA locale di spacehound** (vedi [HTTPS](#https)); su
  `127.0.0.1` è HTTP semplice, che non esce dalla macchina. Il token resta obbligatorio. Esponilo solo su reti fidate, cioè la rete host-only
  o NAT della VM. **Mai sulle interfacce VPN** (`tun*`, `tap*`, `wg*`, `ppp*`, `vpn*`): il setup lo segnala.
- In modalità root il servizio lavora su `~/.cache/spacehound` solo con i permessi **del tuo utente** (mai con quelli
  di root) e si rifiuta di partire se quella cartella è un link simbolico o non è tua.
- L'indirizzo predefinito è `127.0.0.1`. Per l'accesso remoto preferisci un tunnel ssh:
  `ssh -L 8765:127.0.0.1:8765 host`.
- Il controllo dell'header `Host` (contro il DNS rebinding) vale solo quando spacehound ascolta su indirizzi di loopback;
  su un indirizzo di rete la protezione è il token (e HTTPS).
- Fermando il servizio (SIGTERM / `systemctl stop`) le richieste in corso (un download zip, un comando di pulizia ▶)
  hanno 10 secondi per finire, poi vengono interrotte e un comando di pulizia in corso viene terminato.

## HTTPS

Con `--tls auto` (il default) spacehound usa **HTTPS** quando ascolta su un indirizzo non di loopback (`--iface`, un IP
della LAN, `0.0.0.0`) e HTTP semplice su `127.0.0.1` / `::1`. `--tls on` / `--tls off` lo forzano.

- Al primo uso spacehound crea una **autorità di certificazione locale** (`~/.cache/spacehound/tls-ca.pem`, chiave
  `tls-ca-key.pem` 0600, valida 20 anni) e un certificato del server firmato da essa (`tls-cert.pem`, `tls-key.pem`
  0600). Il certificato del server copre ogni indirizzo di ascolto (per `0.0.0.0`: ogni IPv4 non di loopback),
  `127.0.0.1`, `localhost` e `<nomehost>.local` (più il nome host completo se ha un dominio), e viene riemesso in silenzio quando gli indirizzi cambiano o si avvicina la
  scadenza. La CA resta la stessa, quindi la rendi attendibile **una volta sola**. La CA ha **vincoli sui nomi**
  (`nameConstraints` critico): può certificare solo indirizzi privati, di loopback, link-local e CGNAT (10/8, 172.16/12,
  192.168/16, 127/8, 169.254/16, 100.64/10, ::1, fc00::/7, fe80::/10), `localhost`, `<nomehost>.local` e il nome host solo se contiene un punto (un nome singolo come `dev` potrebbe
  essere un dominio pubblico), quindi
  nemmeno una chiave della CA trafugata può impersonare un sito pubblico. Un indirizzo di ascolto pubblico resta fuori dal
  certificato, con un avviso all'avvio: i browser rifiutano HTTPS su di esso. L'impronta SHA-256 stampata con il link
  (`spacehound url`, setup, avvio del server) è quella della CA.
- Finché non rendi attendibile la CA il browser avvisa sul certificato: controlla l'impronta e accetta l'eccezione.
- Per togliere l'avviso rendi attendibile la CA: scaricala dal link in fondo all'interfaccia web (**🔒 Scarica il
  certificato CA di spacehound**, `/spacehound.crt`; la chiave della CA non viene mai servita), poi:
  - **Windows** (usato da Chrome ed Edge): doppio clic -> *Installa certificato* -> *Utente corrente* (o *Computer
    locale*) -> *Colloca tutti i certificati nel seguente archivio* -> **Autorità di certificazione radice attendibili** ->
    Fine, e riavvia il browser;
  - **Firefox** ha il suo archivio: *Impostazioni -> Privacy e sicurezza -> Certificati -> Mostra certificati -> Autorità
    -> Importa*, e spunta *Considera attendibile questa CA per l'identificazione di siti web*.
- **Aggiornando dalla 1.0**: un servizio installato ed esposto in rete passa a `https://` al prossimo riavvio (il vecchio
  link `http://` viene rediretto). `spacehound url` stampa il nuovo link.

## Problemi comuni

| Sintomo | Causa |
|---|---|
| *connection refused* da un altro computer | servizio fermo, oppure in ascolto solo su 127.0.0.1 -> menu "Stato" |
| timeout da un altro computer | firewall (host o VM), oppure IP sbagliato |
| il browser avvisa "connessione non privata" / "potenziale rischio" | normale finché non rendi attendibile la CA di spacehound: confronta l'impronta e accetta, oppure importa la CA (vedi [HTTPS](#https)) |
| avviso "N non leggibili" | servono permessi root -> `spacehound setup` e scegli *root* |
| il file manager non si apre | `sudo apt install thunar`, oppure `--file-manager <cmd>`; la sessione grafica deve essere raggiungibile |
| L'IP di eth1 è cambiato (DHCP) | menu di setup -> riavvia |
| il servizio root termina con "`~/.cache/spacehound`: is a symlink" / "owned by uid ..." | rendila una cartella normale di tua proprietà: `rm -rf ~/.cache/spacehound` (l'indice viene ricreato) |

## File

| Cosa | Dove |
|---|---|
| Indice, token, log, certificato | `~/.cache/spacehound/` (`index.db`, `index.db.new`, `token` 0600, `server.log`, `tls-ca.pem`, `tls-ca-key.pem` 0600, `tls-cert.pem`, `tls-key.pem` 0600), oppure `$SPACEHOUND_DATA_DIR`; circa 100-150 MB per milione di file |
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
