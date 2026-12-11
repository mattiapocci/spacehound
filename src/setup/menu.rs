//! Interactive menu (port of `main_menu` and friends of DiskWatch's installer).
//!
//! With `SPACEHOUND_TEST_HOME` everything happens inside that directory and
//! every command that would touch the real system (systemctl, journalctl,
//! loginctl, sudo, firewall, other programs' processes) is printed and skipped.

use super::conf::{shell_quote, Autostart, Expose, InstallConf, Mode};
use super::unit::{exec_path, is_deb_bin, system_unit, user_unit, ROOT_BIN, SYS_UNIT, UNIT};
use super::{
    access_urls, conf_path, data_dir, iface_choices, load_conf_or_default, read_token,
    uncertifiable_ips, uses_tls, Lang,
};
use crate::env::{real_user, RealUser};
use crate::net::{is_vpn_iface, list_ifaces};
use anyhow::{bail, Context, Result};
use nix::unistd::geteuid;
use std::cell::Cell;
use std::io::{BufRead, IsTerminal, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const ROOT_DIR: &str = "/usr/local/lib/spacehound";
const DW_UNIT: &str = "diskwatch.service";
const DW_SYS_UNIT: &str = "/etc/systemd/system/diskwatch.service";
const DW_ROOT_APP_DIR: &str = "/opt/diskwatch";
const DW_PROC: &str = r"python3 .*diskwatch\.py";

pub fn run_menu(home_override: Option<PathBuf>, lang: Lang) -> Result<()> {
    if geteuid().is_root() {
        if let Ok(su) = std::env::var("SUDO_USER") {
            if !su.is_empty() && su != "root" {
                bail!(
                    "{}",
                    lang.tr(
                        "Lancialo come utente normale (senza sudo): chiederà la password solo quando serve.",
                        "Run it as a normal user (without sudo): it asks for the password only when needed."
                    )
                );
            }
        }
    }
    let mut user = real_user();
    let dry = home_override.is_some();
    if let Some(h) = home_override {
        user.home = h;
    }
    let exe = std::env::current_exe().context("current executable")?;
    Setup::new(user, lang, dry, exe).main_menu()
}

struct Setup {
    lang: Lang,
    color: bool,
    user: RealUser,
    conf: PathBuf,
    data: PathBuf,
    user_unit: PathBuf,
    exe: PathBuf,
    is_root: bool,
    /// test home: never touch the real system
    dry: bool,
    sudo_ok: Cell<bool>,
}

fn has_cmd(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|d| {
            std::fs::metadata(d.join(name)).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
        })
    })
}

fn human(b: u64) -> String {
    let mut v = b as f64;
    for u in ["B", "K", "M", "G", "T"] {
        if v < 1024.0 {
            return if u == "B" {
                format!("{b}B")
            } else {
                format!("{v:.1}{u}")
            };
        }
        v /= 1024.0;
    }
    format!("{v:.1}P")
}

/// Thousands separator: `.` in Italian, `,` in English.
fn thousands(n: &str, sep: char) -> String {
    let mut out = String::new();
    for (i, c) in n.chars().enumerate() {
        if i > 0 && (n.len() - i) % 3 == 0 {
            out.push(sep);
        }
        out.push(c);
    }
    out
}

struct Proc {
    pid: i32,
    uid: u32,
}

impl Setup {
    fn new(user: RealUser, lang: Lang, dry: bool, exe: PathBuf) -> Setup {
        let home = user.home.clone();
        Setup {
            lang,
            color: std::io::stdout().is_terminal(),
            conf: conf_path(&home),
            data: data_dir(&home),
            user_unit: home.join(".config/systemd/user").join(UNIT),
            user,
            exe,
            is_root: geteuid().is_root(),
            dry,
            sudo_ok: Cell::new(false),
        }
    }

    fn home(&self) -> &Path {
        &self.user.home
    }

    fn t<'a>(&self, it: &'a str, en: &'a str) -> &'a str {
        self.lang.tr(it, en)
    }

    // ------------------------------------------------------------ output
    fn paint(&self, code: &str, s: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    fn say(&self, s: &str) {
        println!("{s}");
    }
    fn dim(&self, s: &str) {
        println!("{}", self.paint("2", s));
    }
    fn ok(&self, s: &str) {
        println!("{} {s}", self.paint("32", "✔"));
    }
    fn warn(&self, s: &str) {
        println!("{}", self.paint("33", &format!("⚠ {s}")));
    }
    fn err(&self, s: &str) {
        eprintln!("{}", self.paint("31", &format!("✘ {s}")));
    }
    fn title(&self, s: &str) {
        let hr = "─".repeat(60);
        println!();
        println!("{}", self.paint("2", &hr));
        println!("{}", self.paint("1;36", s));
        println!("{}", self.paint("2", &hr));
    }

    // ------------------------------------------------------------ input
    fn read_line(&self, prompt: &str) -> Result<String> {
        print!("{prompt}");
        std::io::stdout().flush()?;
        let mut s = String::new();
        if std::io::stdin().lock().read_line(&mut s)? == 0 {
            println!();
            bail!("stdin closed");
        }
        Ok(s.trim().to_string())
    }

    fn ask(&self, q: &str, def: &str) -> Result<String> {
        if def.is_empty() {
            self.read_line(&format!("{q}: "))
        } else {
            let r = self.read_line(&format!("{q} {}: ", self.paint("2", &format!("[{def}]"))))?;
            Ok(if r.is_empty() { def.to_string() } else { r })
        }
    }

    fn yesno(&self, q: &str, def: bool) -> Result<bool> {
        let hint = match (self.lang, def) {
            (Lang::It, true) => "S/n",
            (Lang::It, false) => "s/N",
            (Lang::En, true) => "Y/n",
            (Lang::En, false) => "y/N",
        };
        loop {
            let r = self.read_line(&format!("{q} {}: ", self.paint("2", &format!("[{hint}]"))))?;
            match r.to_lowercase().as_str() {
                "" => return Ok(def),
                "s" | "si" | "sì" | "y" | "yes" => return Ok(true),
                "n" | "no" => return Ok(false),
                _ => {}
            }
        }
    }

    /// 1-based index of the chosen option.
    fn choose<S: AsRef<str>>(&self, q: &str, def: usize, opts: &[S]) -> Result<usize> {
        println!("{}", self.paint("1", q));
        for (i, o) in opts.iter().enumerate() {
            println!(
                "  {} {}",
                self.paint("36", &format!("{})", i + 1)),
                o.as_ref()
            );
        }
        loop {
            let label = self.t("Scelta", "Choice");
            let r = self.read_line(&format!(
                "{label} {}: ",
                self.paint("2", &format!("[{def}]"))
            ))?;
            let n = if r.is_empty() {
                Some(def)
            } else {
                r.parse().ok()
            };
            match n {
                Some(n) if (1..=opts.len()).contains(&n) => return Ok(n),
                _ => self.warn(&format!(
                    "{} 1-{}",
                    self.t("numero da", "a number from"),
                    opts.len()
                )),
            }
        }
    }

    // ------------------------------------------------------------ commands
    fn argv(&self, sudo: bool, args: &[&str]) -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        if sudo && !self.is_root {
            v.push("sudo".into());
        }
        v.extend(args.iter().map(|s| s.to_string()));
        v
    }

    fn skipped(&self, argv: &[String]) {
        let line = argv
            .iter()
            .map(|a| shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        self.dim(&format!(
            "  (SPACEHOUND_TEST_HOME: {} {line})",
            self.t("saltato", "skipped")
        ));
    }

    fn command(argv: &[String]) -> Command {
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        c
    }

    /// Run a command that changes the system, output to the terminal. Skipped
    /// (and reported as success) under a test home.
    fn act(&self, sudo: bool, args: &[&str]) -> Result<bool> {
        let argv = self.argv(sudo, args);
        if self.dry {
            self.skipped(&argv);
            return Ok(true);
        }
        if sudo {
            self.need_sudo()?;
        }
        Ok(Self::command(&argv).status().is_ok_and(|s| s.success()))
    }

    /// Like `act` with the output discarded.
    fn act_quiet(&self, sudo: bool, args: &[&str]) -> Result<bool> {
        let argv = self.argv(sudo, args);
        if self.dry {
            self.skipped(&argv);
            return Ok(true);
        }
        if sudo {
            self.need_sudo()?;
        }
        Ok(Self::command(&argv)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success()))
    }

    /// Stdout of a read-only command (None on failure). Read-only commands
    /// run under a test home too, except through sudo.
    fn output(&self, args: &[&str]) -> Option<String> {
        let o = Command::new(args[0])
            .args(&args[1..])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        o.status
            .success()
            .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
    }

    /// `sudo -n <args>` (no password prompt), or the bare command as root.
    fn sudo_output(&self, args: &[&str]) -> Option<String> {
        if self.dry {
            return None;
        }
        let mut v = if self.is_root {
            vec![]
        } else {
            vec!["sudo", "-n"]
        };
        v.extend_from_slice(args);
        self.output(&v)
    }

    fn need_sudo(&self) -> Result<()> {
        if self.is_root || self.dry || self.sudo_ok.get() {
            return Ok(());
        }
        self.dim(self.t("(serve sudo)", "(sudo needed)"));
        let ok = Command::new("sudo")
            .arg("-v")
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            bail!("{}", self.t("sudo non disponibile", "sudo not available"));
        }
        self.sudo_ok.set(true);
        Ok(())
    }

    /// `systemctl [--user] is-active`: None under a test home.
    fn service_active(&self, mode: Mode) -> Option<bool> {
        if self.dry {
            return None;
        }
        let mut c = Command::new("systemctl");
        if mode == Mode::User {
            c.arg("--user");
        }
        Some(
            c.args(["is-active", "--quiet", UNIT])
                .status()
                .is_ok_and(|s| s.success()),
        )
    }

    fn systemctl(&self, mode: Mode, args: &[&str], quiet: bool) -> Result<bool> {
        let mut v = vec!["systemctl"];
        if mode == Mode::User {
            v.push("--user");
        }
        v.extend_from_slice(args);
        let sudo = mode == Mode::Root;
        if quiet {
            self.act_quiet(sudo, &v)
        } else {
            self.act(sudo, &v)
        }
    }

    fn journal(&self, mode: Mode, n: &str) -> Result<()> {
        let mut v = vec!["journalctl"];
        if mode == Mode::User {
            v.push("--user");
        }
        v.extend_from_slice(&["-u", UNIT, "-n", n, "--no-pager"]);
        self.act(mode == Mode::Root, &v).map(|_| ())
    }

    /// Write a root-owned file (through `sudo tee`).
    fn write_root_file(&self, path: &str, content: &str) -> Result<()> {
        if self.dry {
            self.skipped(&self.argv(true, &["tee", path]));
            return Ok(());
        }
        if self.is_root {
            return std::fs::write(path, content).with_context(|| format!("write {path}"));
        }
        self.need_sudo()?;
        let mut child = Command::new("sudo")
            .args(["tee", path])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        child
            .stdin
            .take()
            .context("stdin")?
            .write_all(content.as_bytes())?;
        if !child.wait()?.success() {
            bail!("sudo tee {path}");
        }
        Ok(())
    }

    // ------------------------------------------------------------ processes
    /// Running spacehound servers (not setup/url/version runs, not us). Under
    /// a test home only those using its data directory.
    fn server_procs(&self) -> Vec<Proc> {
        let me = std::process::id() as i32;
        let want_env = format!("SPACEHOUND_DATA_DIR={}", self.data.display());
        let Ok(rd) = std::fs::read_dir("/proc") else {
            return vec![];
        };
        let mut out = vec![];
        for e in rd.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
                continue;
            };
            if pid == me {
                continue;
            }
            let dir = e.path();
            let comm = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
            if comm.trim_end() != "spacehound" {
                continue;
            }
            let cmdline = std::fs::read(dir.join("cmdline")).unwrap_or_default();
            let arg1 = cmdline.split(|b| *b == 0).nth(1).unwrap_or_default();
            if [&b"setup"[..], b"url", b"version", b"help"].contains(&arg1) {
                continue;
            }
            if self.dry {
                let env = std::fs::read(dir.join("environ")).unwrap_or_default();
                if !env.split(|b| *b == 0).any(|v| v == want_env.as_bytes()) {
                    continue;
                }
            }
            let Ok(m) = std::fs::metadata(&dir) else {
                continue;
            };
            out.push(Proc { pid, uid: m.uid() });
        }
        out
    }

    /// Port of `stop_all`: services and every running server.
    fn stop_all(&self) -> Result<()> {
        self.systemctl(Mode::User, &["stop", UNIT], true)?;
        if Path::new(SYS_UNIT).exists() {
            self.systemctl(Mode::Root, &["stop", UNIT], true)?;
        }
        let procs = self.server_procs();
        let my_uid = nix::unistd::getuid().as_raw();
        for p in &procs {
            if p.uid == my_uid || self.is_root {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(p.pid),
                    nix::sys::signal::Signal::SIGTERM,
                );
            } else {
                self.act_quiet(true, &["kill", &p.pid.to_string()])?;
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !procs.is_empty() && Instant::now() < deadline {
            let alive: Vec<i32> = self.server_procs().iter().map(|p| p.pid).collect();
            if !procs.iter().any(|p| alive.contains(&p.pid)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    }

    // ------------------------------------------------------------ helpers
    fn load(&self) -> InstallConf {
        load_conf_or_default(self.home()).unwrap_or_else(|e| {
            self.warn(&format!("{e:#}"));
            InstallConf::default()
        })
    }

    fn installed(&self) -> bool {
        self.conf.exists()
    }

    fn run_exe(&self, c: &InstallConf) -> PathBuf {
        exec_path(c.mode, &self.exe)
    }

    fn command_line(&self, c: &InstallConf) -> String {
        let mut v = vec![];
        if self.dry || std::env::var_os("SPACEHOUND_DATA_DIR").is_some() {
            v.push(format!(
                "SPACEHOUND_DATA_DIR={}",
                shell_quote(&self.data.to_string_lossy())
            ));
        }
        if c.mode == Mode::Root {
            v.push("sudo".into());
        }
        v.push(shell_quote(&self.run_exe(c).to_string_lossy()));
        v.extend(super::server_args(c).iter().map(|a| shell_quote(a)));
        v.join(" ")
    }

    fn port_busy(&self, port: u16) -> bool {
        let filter = format!("sport = :{port}");
        match self.output(&["ss", "-Hltn", &filter]) {
            Some(o) => !o.trim().is_empty(),
            None => std::net::TcpListener::bind(("0.0.0.0", port)).is_err(),
        }
    }

    fn disk_line(&self) -> Option<(String, String, String, String)> {
        let s = nix::sys::statvfs::statvfs("/").ok()?;
        let f = s.fragment_size() as u64;
        let total = s.blocks() as u64 * f;
        let free = s.blocks_available() as u64 * f;
        let used = total.saturating_sub(s.blocks_free() as u64 * f);
        let pct = if used + free > 0 {
            (used * 100).div_ceil(used + free)
        } else {
            0
        };
        Some((human(used), human(total), format!("{pct}%"), human(free)))
    }

    /// The root-mode binary copy, when the running binary is not trusted as is.
    fn copy_root_bin(&self) -> Result<()> {
        let target = exec_path(Mode::Root, &self.exe);
        let cur = std::fs::canonicalize(&self.exe).unwrap_or_else(|_| self.exe.clone());
        if target != Path::new(ROOT_BIN) || cur == Path::new(ROOT_BIN) {
            return Ok(());
        }
        let src = self.exe.to_string_lossy().into_owned();
        let ok = self.act(
            true,
            &[
                "install", "-D", "-m", "755", "-o", "root", "-g", "root", &src, ROOT_BIN,
            ],
        )?;
        if !ok {
            bail!(
                "{} {ROOT_BIN}",
                self.t("copia non riuscita in", "copy failed to")
            );
        }
        if self.dry {
            return Ok(());
        }
        self.ok(&format!(
            "{} {ROOT_BIN} (root:root 755)",
            self.t("binario copiato in", "binary copied to")
        ));
        Ok(())
    }

    // ------------------------------------------------------------ menu
    fn main_menu(&self) -> Result<()> {
        let banner = self.paint(
            "1;36",
            "  ┌─┐┌─┐┌─┐┌─┐┌─┐┬ ┬┌─┐┬ ┬┌┐┌┌┬┐\n  └─┐├─┘├─┤│  ├┤ ├─┤│ ││ ││││ ││\n  └─┘┴  ┴ ┴└─┘└─┘┴ ┴└─┘└─┘┘└┘─┴┘",
        );
        println!("{banner}");
        self.say(&format!(
            "  {} {VERSION}",
            self.t(
                "Analizzatore spazio disco via web (stile WinDirStat + Everything)",
                "Web disk space analyzer (WinDirStat + Everything style)"
            )
        ));
        let disk = self.disk_line().map_or(String::new(), |(_, _, pct, free)| {
            format!(
                " · {} {pct}, {} {free}",
                self.t("disco / al", "disk / at"),
                self.t("liberi", "free")
            )
        });
        self.dim(&format!(
            "  {}: {}{disk}",
            self.t("utente", "user"),
            self.user.name
        ));
        if self.dry {
            self.warn(&format!(
                "SPACEHOUND_TEST_HOME={}: {}",
                self.home().display(),
                self.t(
                    "systemd, sudo e firewall non vengono toccati",
                    "systemd, sudo and the firewall are not touched"
                )
            ));
        }

        let dw_conf = self.home().join(".config/diskwatch/install.conf");
        if dw_conf.exists() {
            self.title("DiskWatch");
            self.say(&format!(
                "{} {}",
                self.t(
                    "Trovata un'installazione di DiskWatch:",
                    "Found a DiskWatch install:"
                ),
                dw_conf.display()
            ));
            if self.yesno(
                self.t(
                    "Importarne le impostazioni e sostituirla con spacehound?",
                    "Import its settings and replace it with spacehound?",
                ),
                true,
            )? {
                match InstallConf::import_diskwatch(&dw_conf) {
                    Ok(c) => return self.do_install(Some(c), true),
                    Err(e) => self.warn(&format!("{e:#}")),
                }
            }
        }
        self.version_check();

        loop {
            let inst = if self.installed() {
                self.t("installato", "installed")
            } else {
                self.t("non installato", "not installed")
            };
            let q = format!(
                "{} {}",
                self.t("Cosa vuoi fare?", "What do you want to do?"),
                self.paint("2", &format!("({inst})"))
            );
            let def = if self.installed() { 2 } else { 1 };
            let choice = self.choose(
                &q,
                def,
                &[
                    self.t(
                        "Installa / riconfigura (procedura guidata)",
                        "Install / reconfigure (guided)",
                    ),
                    self.t("Stato e indirizzo da aprire", "Status and address to open"),
                    self.t(
                        "Avvia / ferma / riavvia / log",
                        "Start / stop / restart / log",
                    ),
                    self.t(
                        "Aggiorna il binario installato",
                        "Update the installed binary",
                    ),
                    self.t("Rigenera token di accesso", "Regenerate the access token"),
                    self.t("Disinstalla", "Uninstall"),
                    self.t("Esci", "Quit"),
                ],
            )?;
            match choice {
                1 => return self.do_install(None, false),
                2 => self.do_status()?,
                3 => self.do_service()?,
                4 => self.do_update()?,
                5 => self.do_token()?,
                6 => return self.do_uninstall(),
                _ => return Ok(()),
            }
            println!();
        }
    }

    /// Warn when the root-mode copy is a different version from this binary.
    fn version_check(&self) {
        if !Path::new(ROOT_BIN).exists() {
            return;
        }
        let installed = self.output(&[ROOT_BIN, "version"]).unwrap_or_default();
        let installed = installed.trim();
        let mine = format!("spacehound {VERSION}");
        if installed != mine {
            self.warn(&format!(
                "{ROOT_BIN}: «{installed}» ≠ «{mine}»: {}",
                self.t(
                    "usa «Aggiorna il binario installato»",
                    "use «Update the installed binary»"
                )
            ));
        }
    }

    // ------------------------------------------------------------ install
    fn check_deps(&self) {
        self.title(self.t("1/7  Controllo requisiti", "1/7  Checking requirements"));
        self.ok(&format!("spacehound {VERSION} ({})", self.exe.display()));
        if has_cmd("thunar") {
            self.ok(self.t("thunar presente", "thunar found"));
        } else if has_cmd("xdg-open") {
            self.ok(self.t(
                "thunar non trovato: le cartelle si apriranno con xdg-open",
                "thunar not found: folders will open with xdg-open",
            ));
        } else {
            self.warn(self.t(
                "né thunar né xdg-open: il pulsante «Apri» non funzionerà (indica un file manager più avanti)",
                "neither thunar nor xdg-open: the «Open» button won't work (set a file manager later on)",
            ));
        }
        if has_cmd("systemctl") {
            self.ok(self.t("systemd presente", "systemd found"));
        } else {
            self.warn(self.t(
                "systemd assente: niente avvio automatico",
                "no systemd: no automatic start",
            ));
        }
        if let Ok(s) = nix::sys::statvfs::statvfs("/") {
            // Casts are no-ops on 64-bit Linux but needed on 32-bit targets (statvfs field widths vary).
            #[allow(clippy::unnecessary_cast)]
            let free = s.blocks_available() as u64 * s.fragment_size() as u64 / (1024 * 1024);
            self.ok(&format!(
                "{} {free} MB  ({})",
                self.t("spazio libero su /:", "free space on /:"),
                self.t(
                    "l'indice occupa ~100-150 MB ogni milione di file",
                    "the index takes ~100-150 MB per million files"
                )
            ));
            if free < 400 {
                self.warn(self.t(
                    "poco spazio: la prima scansione potrebbe non riuscire a scrivere l'indice",
                    "low space: the first scan may fail to write the index",
                ));
            }
        }
    }

    fn iface_labels(&self) -> (Vec<String>, Vec<String>) {
        let mut names = vec![];
        let mut labels = vec![];
        for (name, base) in iface_choices(&list_ifaces()) {
            let note = if is_vpn_iface(&name) {
                format!(
                    " {}",
                    self.paint(
                        "31",
                        self.t(
                            "⚠ VPN: sconsigliato (rete del cliente!)",
                            "⚠ VPN: not recommended (customer network!)"
                        )
                    )
                )
            } else if ["docker", "br-", "veth", "virbr"]
                .iter()
                .any(|p| name.starts_with(p))
            {
                format!(
                    " {}",
                    self.paint("2", self.t("(rete container)", "(container network)"))
                )
            } else {
                String::new()
            };
            labels.push(format!("{base}{note}"));
            names.push(name);
        }
        (names, labels)
    }

    /// What to expect from the HTTPS certificate (signed by spacehound's local CA).
    fn https_note(&self) {
        self.dim(self.t(
            "In rete il servizio usa HTTPS con un certificato firmato da una CA locale di spacehound: il browser \
             avvisa finché non la rendi attendibile (puoi accettare l'eccezione). Per togliere l'avviso scarica il \
             certificato CA dal link in fondo all'interfaccia web e importalo: su Windows in \"Autorità di \
             certificazione radice attendibili\" (Chrome ed Edge usano l'archivio di Windows); in Firefox in \
             Impostazioni -> Certificati -> Autorità -> Importa (attendibile per i siti web). Confronta l'impronta SHA-256.",
            "On the network the service uses HTTPS with a certificate signed by a local spacehound CA: the browser \
             warns until you trust it (you can accept the exception). To remove the warning download the CA \
             certificate from the link at the bottom of the web UI and import it: on Windows into \"Trusted Root \
             Certification Authorities\" (Chrome and Edge use the Windows store); in Firefox under Settings -> \
             Certificates -> Authorities -> Import (trust for websites). Compare the SHA-256 fingerprint.",
        ));
    }

    fn ask_expose(&self, c: &mut InstallConf) -> Result<()> {
        loop {
            self.title(self.t("4/7  Da dove raggiungerlo", "4/7  Where to reach it from"));
            let (names, labels) = self.iface_labels();
            self.say(self.t("Interfacce con IPv4:", "Interfaces with IPv4:"));
            for l in &labels {
                self.say(&format!("   - {l}"));
            }
            println!();
            let def = match c.expose {
                Expose::Local => 1,
                Expose::Iface(_) => 2,
                Expose::All => 3,
            };
            let typical = self.paint("2", self.t("<- tipico", "<- typical"));
            let not_rec = self.paint("31", self.t("(sconsigliato)", "(not recommended)"));
            let choice = self.choose(
                self.t("Esposizione:", "Exposure:"),
                def,
                &[
                    self.t(
                        "solo locale 127.0.0.1 (browser su questa macchina, oppure tunnel ssh -L)",
                        "local only 127.0.0.1 (browser on this machine, or an ssh -L tunnel)",
                    )
                    .to_string(),
                    format!(
                        "{}  {typical}",
                        self.t(
                            "una sola interfaccia (es. eth1 verso Windows/host della VM)",
                            "a single interface (e.g. eth1 towards Windows/the VM host)"
                        )
                    ),
                    format!(
                        "{} {not_rec}",
                        self.t("tutte le interfacce 0.0.0.0", "all interfaces 0.0.0.0")
                    ),
                ],
            )?;
            match choice {
                1 => c.expose = Expose::Local,
                2 => {
                    if names.is_empty() {
                        bail!(
                            "{}",
                            self.t("nessuna interfaccia con IPv4", "no interface with IPv4")
                        );
                    }
                    let cur = match &c.expose {
                        Expose::Iface(i) => i.clone(),
                        _ => "eth1".into(),
                    };
                    let def = names.iter().position(|n| *n == cur).map_or(1, |i| i + 1);
                    let q = self.t("Quale interfaccia?", "Which interface?");
                    let i = self.choose(q, def, &labels)?;
                    let name = names[i - 1].clone();
                    if is_vpn_iface(&name) {
                        self.warn(&format!(
                            "{name} {}",
                            self.t(
                                "sembra una VPN: chi è su quella rete vedrebbe il servizio.",
                                "looks like a VPN: anyone on that network would see the service."
                            )
                        ));
                        if !self.yesno(self.t("Confermi comunque?", "Confirm anyway?"), false)? {
                            continue;
                        }
                    }
                    self.dim(self.t(
                        "L'IP viene letto all'avvio: se il DHCP lo cambia basta riavviare il servizio.",
                        "The IP is read at startup: if DHCP changes it, just restart the service.",
                    ));
                    c.expose = Expose::Iface(name);
                    self.https_note();
                }
                _ => {
                    self.warn(self.t(
                        "Raggiungibile da OGNI rete a cui la macchina è collegata (VPN cliente inclusa).",
                        "Reachable from EVERY network this machine is connected to (customer VPN included).",
                    ));
                    self.warn(self.t(
                        "HTTPS con la CA locale di spacehound: chi ha il token può cancellare file.",
                        "HTTPS with spacehound's local CA: anyone with the token can delete files.",
                    ));
                    let word = self.t("SI", "YES");
                    let q = format!(
                        "{} {word} {}",
                        self.t("Scrivi", "Type"),
                        self.t("per confermare", "to confirm")
                    );
                    let r = self.ask(&q, "")?;
                    if r == word {
                        c.expose = Expose::All;
                        self.https_note();
                    } else {
                        self.say(
                            self.t("annullato, uso solo locale", "cancelled, using local only"),
                        );
                        c.expose = Expose::Local;
                    }
                }
            }
            return Ok(());
        }
    }

    fn ask_port(&self, c: &mut InstallConf, migrate: bool) -> Result<()> {
        self.title(self.t("5/7  Porta", "5/7  Port"));
        loop {
            let r = self.ask(self.t("Porta TCP", "TCP port"), &c.port.to_string())?;
            let Some(port) = r.parse::<u16>().ok().filter(|p| *p > 1023) else {
                self.warn(self.t("porta 1024-65535", "port 1024-65535"));
                continue;
            };
            if self.port_busy(port) {
                let filter = format!("sport = :{port}");
                let owners = self.output(&["ss", "-Hltnp", &filter]).unwrap_or_default();
                if !self.server_procs().is_empty() || owners.contains("spacehound") {
                    self.dim(self.t(
                        "occupata da uno spacehound già attivo: verrà riavviato",
                        "used by a running spacehound: it will be restarted",
                    ));
                } else if migrate
                    && (owners.contains("python3")
                        || self.output(&["pgrep", "-f", DW_PROC]).is_some())
                {
                    self.dim(self.t(
                        "occupata da DiskWatch: verrà fermato",
                        "used by DiskWatch: it will be stopped",
                    ));
                } else {
                    self.warn(&format!(
                        "{} {port} {}",
                        self.t("porta", "port"),
                        self.t("occupata da un altro programma", "used by another program")
                    ));
                    continue;
                }
            }
            c.port = port;
            return Ok(());
        }
    }

    fn do_install(&self, preset: Option<InstallConf>, migrate: bool) -> Result<()> {
        let mut c = preset.unwrap_or_else(|| self.load());
        self.check_deps();

        self.title(self.t("2/7  Cosa indicizzare", "2/7  What to index"));
        self.say(self.t(
            "Di default indicizza tutto / restando sullo stesso filesystem (salta /proc, /sys, snap, tmpfs...).",
            "By default it indexes all of / staying on the same filesystem (skips /proc, /sys, snap, tmpfs...).",
        ));
        loop {
            let r = self.ask(
                self.t("Cartella radice", "Root folder"),
                &c.root_dir.to_string_lossy(),
            )?;
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
            if let Some(dir) = super::resolve_root_dir(&r, self.home(), &cwd) {
                c.root_dir = dir;
                break;
            }
            self.warn(&format!("{}: {r}", self.t("non esiste", "does not exist")));
        }

        self.title(self.t("3/7  Con quali permessi", "3/7  With which permissions"));
        self.say(self.t(
            "Come utente non vede /root, parte di /var/lib, docker ecc. e non può cancellare file di sistema.",
            "As a user it cannot see /root, part of /var/lib, docker etc. and cannot delete system files.",
        ));
        self.say(&format!(
            "{} {}.",
            self.t(
                "Come root vede e può cancellare tutto (cartelle di sistema comunque protette). Il file manager si apre sempre come",
                "As root it sees and can delete everything (system folders stay protected). The file manager always opens as"
            ),
            self.user.name
        ));
        let def = if c.mode == Mode::Root { 2 } else { 1 };
        let choice = self.choose(
            self.t("Eseguire spacehound come:", "Run spacehound as:"),
            def,
            &[
                format!(
                    "{} {} {}",
                    self.t("utente", "user"),
                    self.user.name,
                    self.t("(consigliato, niente sudo)", "(recommended, no sudo)")
                ),
                self.t(
                    "root (vista completa, richiede sudo)",
                    "root (full view, needs sudo)",
                )
                .to_string(),
            ],
        )?;
        c.mode = if choice == 2 { Mode::Root } else { Mode::User };
        if c.mode == Mode::Root {
            if exec_path(Mode::Root, &self.exe) == Path::new(ROOT_BIN) {
                self.dim(&format!(
                    "{} {ROOT_BIN} (root:root 755)",
                    self.t(
                        "Il servizio di root userà una copia del binario in",
                        "The root service will use a copy of the binary in"
                    )
                ));
            }
            if !has_cmd("systemctl") {
                self.warn(self.t(
                    "senza systemd la modalità root va avviata a mano con sudo",
                    "without systemd root mode must be started by hand with sudo",
                ));
            }
        }

        self.ask_expose(&mut c)?;
        self.ask_port(&mut c, migrate)?;

        self.title(self.t("6/7  Avvio e manutenzione", "6/7  Startup and maintenance"));
        if has_cmd("systemctl") {
            let def = if c.autostart == Autostart::Manual {
                2
            } else {
                1
            };
            let choice = self.choose(
                self.t("Avvio:", "Startup:"),
                def,
                &[
                    self.t(
                        "servizio systemd: parte da solo a ogni avvio/login (consigliato)",
                        "systemd service: starts by itself at every boot/login (recommended)",
                    ),
                    self.t(
                        "manuale: lo avvii tu (dal menu o con il comando stampato alla fine)",
                        "manual: you start it (from the menu or with the command printed at the end)",
                    ),
                ],
            )?;
            c.autostart = if choice == 1 {
                Autostart::Service
            } else {
                Autostart::Manual
            };
        } else {
            c.autostart = Autostart::Manual;
        }
        let def = match c.rescan_hours {
            6 => 2,
            24 => 3,
            _ => 1,
        };
        let choice = self.choose(
            self.t(
                "Riscansione automatica del disco:",
                "Automatic disk rescan:",
            ),
            def,
            &[
                self.t(
                    "mai (pulsante Riscansiona nella pagina)",
                    "never (Rescan button in the page)",
                ),
                self.t("ogni 6 ore", "every 6 hours"),
                self.t("ogni 24 ore", "every 24 hours"),
            ],
        )?;
        c.rescan_hours = [0, 6, 24][choice - 1];
        let r = self.ask(
            self.t(
                "File manager per «Apri» (auto = thunar se presente, altrimenti xdg-open)",
                "File manager for «Open» (auto = thunar if present, else xdg-open)",
            ),
            c.file_manager.as_deref().unwrap_or("auto"),
        )?;
        c.file_manager = Some(r).filter(|s| s != "auto" && !s.is_empty());

        self.title(self.t("7/7  Riepilogo", "7/7  Summary"));
        let (expose, iface) = match &c.expose {
            Expose::Local => ("local", String::new()),
            Expose::Iface(i) => ("iface", format!(" ({i})")),
            Expose::All => ("all", String::new()),
        };
        let rows = [
            (
                self.t("Radice", "Root"),
                c.root_dir.to_string_lossy().into_owned(),
            ),
            (
                self.t("Permessi", "Permissions"),
                if c.mode == Mode::Root { "root" } else { "user" }.into(),
            ),
            (
                self.t("Esposizione", "Exposure"),
                format!("{expose}{iface}"),
            ),
            (self.t("Porta", "Port"), c.port.to_string()),
            (
                self.t("Avvio", "Startup"),
                if c.autostart == Autostart::Service {
                    "service"
                } else {
                    "manual"
                }
                .into(),
            ),
            (
                self.t("Riscansione", "Rescan"),
                if c.rescan_hours == 0 {
                    self.t("mai", "never").into()
                } else {
                    format!("{} {} h", self.t("ogni", "every"), c.rescan_hours)
                },
            ),
            (
                "File manager",
                c.file_manager.clone().unwrap_or_else(|| "auto".into()),
            ),
            (
                self.t("Binario", "Binary"),
                self.run_exe(&c).to_string_lossy().into_owned(),
            ),
        ];
        for (k, v) in rows {
            self.say(&format!("  {:<14}{v}", format!("{k}:")));
        }
        if migrate {
            self.say(&format!(
                "  {}",
                self.t(
                    "DiskWatch verrà fermato e rimosso.",
                    "DiskWatch will be stopped and removed."
                )
            ));
        }
        println!();
        if !self.yesno(self.t("Procedo?", "Proceed?"), true)? {
            self.say(self.t("annullato", "cancelled"));
            return Ok(());
        }

        if c.mode == Mode::Root || (c.expose != Expose::Local && self.firewall_active()) {
            self.need_sudo()?;
        }
        // DiskWatch is only stopped here (it may hold the port); it is removed
        // once the new binary and configuration are in place.
        if migrate {
            self.stop_diskwatch()?;
        }
        self.stop_all()?;
        // the other mode's previous install
        if c.mode == Mode::User && (Path::new(SYS_UNIT).exists() || Path::new(ROOT_DIR).exists()) {
            self.systemctl(Mode::Root, &["disable", "--now", UNIT], true)?;
            self.act(true, &["rm", "-f", SYS_UNIT])?;
            self.act(true, &["rm", "-rf", ROOT_DIR])?;
            self.systemctl(Mode::Root, &["daemon-reload"], false)?;
        }
        if c.mode == Mode::Root && self.user_unit.exists() {
            self.systemctl(Mode::User, &["disable", "--now", UNIT], true)?;
            let _ = std::fs::remove_file(&self.user_unit);
            self.systemctl(Mode::User, &["daemon-reload"], false)?;
        }
        if c.mode == Mode::Root {
            self.copy_root_bin()?;
        }
        std::fs::create_dir_all(&self.data)
            .with_context(|| format!("create {}", self.data.display()))?;
        c.save(&self.conf)?;
        self.ok(&format!(
            "{} {}",
            self.t("configurazione salvata in", "configuration saved to"),
            self.conf.display()
        ));
        if migrate {
            self.remove_diskwatch()?;
        }

        if c.expose != Expose::Local {
            self.setup_firewall(&c)?;
        }
        if c.autostart == Autostart::Service {
            self.install_service(&c)?;
        } else {
            self.start_manual(&c)?;
        }
        self.show_url(&c);
        self.title(self.t("Fatto", "Done"));
        self.say(self.t(
            "Rilancia «spacehound setup» in qualsiasi momento per: stato/URL, cambiare esposizione, aggiornare, disinstallare.",
            "Run «spacehound setup» again any time for: status/URL, changing exposure, updating, uninstalling.",
        ));
        self.say(self.t(
            "La prima scansione di / richiede qualche minuto (barra in alto nella pagina).",
            "The first scan of / takes a few minutes (bar at the top of the page).",
        ));
        Ok(())
    }

    fn install_service(&self, c: &InstallConf) -> Result<()> {
        let exe = self.run_exe(c);
        if c.mode == Mode::Root {
            self.write_root_file(SYS_UNIT, &system_unit(c, &exe, &self.user))?;
            self.systemctl(Mode::Root, &["daemon-reload"], false)?;
            self.systemctl(Mode::Root, &["enable", "--now", UNIT], true)?;
            self.systemctl(Mode::Root, &["restart", UNIT], false)?;
        } else {
            if let Some(d) = self.user_unit.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(&self.user_unit, user_unit(c, &exe))
                .with_context(|| format!("write {}", self.user_unit.display()))?;
            self.systemctl(Mode::User, &["daemon-reload"], false)?;
            self.systemctl(Mode::User, &["enable", "--now", UNIT], true)?;
            self.systemctl(Mode::User, &["restart", UNIT], false)?;
        }
        self.check_started(c.mode)?;
        if c.mode == Mode::User && !self.dry {
            let linger = self
                .output(&[
                    "loginctl",
                    "show-user",
                    &self.user.name,
                    "-p",
                    "Linger",
                    "--value",
                ])
                .unwrap_or_default();
            if linger.trim() != "yes" {
                self.dim(self.t(
                    "Il servizio utente parte quando fai login (desktop o ssh).",
                    "The user service starts when you log in (desktop or ssh).",
                ));
                if self.yesno(
                    self.t(
                        "Vuoi che parta già al boot anche senza login? (loginctl enable-linger, sudo)",
                        "Start it at boot even without a login? (loginctl enable-linger, sudo)",
                    ),
                    false,
                )? && self.act(true, &["loginctl", "enable-linger", &self.user.name])?
                {
                    self.ok(self.t("linger attivo", "linger enabled"));
                }
            }
        }
        Ok(())
    }

    fn check_started(&self, mode: Mode) -> Result<()> {
        if self.dry {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(2));
        if self.service_active(mode) == Some(true) {
            let what = if mode == Mode::Root {
                format!(
                    "{} ({UNIT})",
                    self.t("servizio di sistema attivo", "system service running")
                )
            } else {
                format!(
                    "{} (systemctl --user status {UNIT})",
                    self.t("servizio utente attivo", "user service running")
                )
            };
            self.ok(&what);
            Ok(())
        } else {
            self.err(self.t("servizio non partito:", "the service did not start:"));
            self.journal(mode, "20")?;
            bail!("{UNIT}");
        }
    }

    fn start_manual(&self, c: &InstallConf) -> Result<()> {
        let q = self.t(
            "Avviarlo adesso in background?",
            "Start it now in the background?",
        );
        if !self.yesno(q, true)? {
            self.say(&format!(
                "{} {}",
                self.t(
                    "Avvialo quando vuoi con:",
                    "Start it whenever you like with:"
                ),
                self.command_line(c)
            ));
            return Ok(());
        }
        let exe = self.run_exe(c);
        let args = super::server_args(c);
        let data_env = format!("SPACEHOUND_DATA_DIR={}", self.data.display());
        let mut cmd = if c.mode == Mode::Root && !self.is_root {
            if self.dry {
                let mut v = vec!["sudo".to_string(), "env".into(), data_env, "setsid".into()];
                v.push(exe.to_string_lossy().into_owned());
                v.extend(args);
                self.skipped(&v);
                return Ok(());
            }
            self.need_sudo()?;
            let mut cmd = Command::new("sudo");
            cmd.args(["-n", "--", "env"])
                .arg(&data_env)
                .arg("setsid")
                .arg(&exe)
                .args(&args);
            cmd
        } else {
            let mut cmd = Command::new(&exe);
            cmd.args(&args).env("SPACEHOUND_DATA_DIR", &self.data);
            cmd
        };
        std::fs::create_dir_all(&self.data)?;
        let log = self.data.join("server.log");
        // never through a symlink planted in the data directory
        let f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
            .open(&log)
            .with_context(|| format!("create {}", log.display()))?;
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(f.try_clone()?)
            .stderr(f)
            .process_group(0)
            .spawn()
            .with_context(|| format!("start {}", exe.display()))?;
        std::thread::sleep(Duration::from_secs(2));
        if let Some(st) = child.try_wait()? {
            self.err(&format!(
                "{} ({st}):",
                self.t("non è partito", "it did not start")
            ));
            self.tail(&log, 20);
            bail!("{}", log.display());
        }
        self.ok(&format!(
            "{} (log: {}). {} {}",
            self.t("avviato", "started"),
            log.display(),
            self.t(
                "Si ferma al riavvio: rilancialo con",
                "It stops at reboot: start it again with"
            ),
            self.command_line(c)
        ));
        Ok(())
    }

    fn tail(&self, path: &Path, n: usize) {
        match std::fs::read_to_string(path) {
            Ok(s) => {
                let lines: Vec<&str> = s.lines().collect();
                for l in &lines[lines.len().saturating_sub(n)..] {
                    self.say(l);
                }
            }
            Err(_) => self.warn(self.t("nessun log", "no log")),
        }
    }

    /// Stop DiskWatch (services and processes) without uninstalling it: it
    /// must free the port before spacehound starts, but stays installed until
    /// spacehound is in place (see `remove_diskwatch`).
    fn stop_diskwatch(&self) -> Result<()> {
        self.title(self.t("Arresto DiskWatch", "Stopping DiskWatch"));
        self.act_quiet(false, &["systemctl", "--user", "stop", DW_UNIT])?;
        if Path::new(DW_SYS_UNIT).exists() || Path::new(DW_ROOT_APP_DIR).exists() {
            self.act_quiet(true, &["systemctl", "stop", DW_UNIT])?;
        }
        self.act_quiet(false, &["pkill", "-u", &self.user.name, "-f", DW_PROC])?;
        if !self.dry
            && self
                .output(&["pgrep", "-u", "root", "-f", DW_PROC])
                .is_some()
        {
            self.act_quiet(true, &["pkill", "-u", "root", "-f", DW_PROC])?;
        }
        Ok(())
    }

    /// Uninstall the (already stopped) DiskWatch.
    fn remove_diskwatch(&self) -> Result<()> {
        self.title(self.t("Rimozione DiskWatch", "Removing DiskWatch"));
        let home = self.home().to_path_buf();
        self.act_quiet(false, &["systemctl", "--user", "disable", DW_UNIT])?;
        let _ = std::fs::remove_file(home.join(".config/systemd/user").join(DW_UNIT));
        self.act_quiet(false, &["systemctl", "--user", "daemon-reload"])?;
        if Path::new(DW_SYS_UNIT).exists() || Path::new(DW_ROOT_APP_DIR).exists() {
            self.act_quiet(true, &["systemctl", "disable", DW_UNIT])?;
            self.act(true, &["rm", "-f", DW_SYS_UNIT])?;
            self.act(true, &["rm", "-rf", DW_ROOT_APP_DIR])?;
            self.act(true, &["systemctl", "daemon-reload"])?;
        }
        let _ = std::fs::remove_dir_all(home.join(".local/share/diskwatch"));
        let _ = std::fs::remove_file(home.join(".local/bin/diskwatch"));
        let _ = std::fs::remove_dir_all(home.join(".config/diskwatch"));
        self.ok(self.t(
            "DiskWatch fermato e rimosso",
            "DiskWatch stopped and removed",
        ));
        let cache = home.join(".cache/diskwatch");
        if cache.exists() {
            self.dim(&format!(
                "{} {}",
                self.t(
                    "Indice e token di DiskWatch restano in",
                    "DiskWatch's index and token remain in"
                ),
                cache.display()
            ));
        }
        Ok(())
    }

    // ------------------------------------------------------------ firewall
    fn firewall_active(&self) -> bool {
        has_cmd("ufw")
            && self
                .sudo_output(&["ufw", "status"])
                .is_some_and(|o| o.contains("Status: active"))
    }

    fn setup_firewall(&self, c: &InstallConf) -> Result<()> {
        self.title("Firewall");
        if self.dry {
            self.dim(&format!(
                "  (SPACEHOUND_TEST_HOME: {})",
                self.t("firewall non toccato", "firewall not touched")
            ));
            return Ok(());
        }
        let iface = match &c.expose {
            Expose::Iface(i) => Some(i.as_str()),
            _ => None,
        };
        let port = c.port.to_string();
        if has_cmd("ufw") {
            self.need_sudo()?;
            if self.firewall_active() {
                let mut rule = vec!["allow"];
                if let Some(i) = iface {
                    rule.extend(["in", "on", i]);
                }
                rule.extend(["to", "any", "port", &port, "proto", "tcp"]);
                let q = format!(
                    "{} 'ufw {}'?",
                    self.t("ufw attivo: aggiungo la regola", "ufw active: add the rule"),
                    rule.join(" ")
                );
                if self.yesno(&q, true)? {
                    let mut v = vec!["ufw"];
                    v.extend(rule);
                    if self.act(true, &v)? {
                        self.ok(self.t("regola ufw aggiunta", "ufw rule added"));
                    }
                }
                return Ok(());
            }
        }
        let pol = if has_cmd("iptables") {
            self.sudo_output(&["iptables", "-S", "INPUT"])
                .unwrap_or_default()
        } else {
            String::new()
        };
        let pol = pol.lines().next().unwrap_or("");
        if pol == "-P INPUT DROP" || pol == "-P INPUT REJECT" {
            let q = format!(
                "{} {port} {}?",
                self.t(
                    "iptables blocca l'ingresso: aggiungo regola ACCEPT per la porta",
                    "iptables blocks incoming traffic: add an ACCEPT rule for port"
                ),
                self.t("(non persistente)", "(not persistent)")
            );
            if self.yesno(&q, true)? {
                let mut v = vec!["iptables", "-I", "INPUT"];
                if let Some(i) = iface {
                    v.extend(["-i", i]);
                }
                v.extend(["-p", "tcp", "--dport", &port, "-j", "ACCEPT"]);
                if self.act(true, &v)? {
                    self.ok(self.t("regola iptables aggiunta", "iptables rule added"));
                }
            }
        } else {
            self.ok(self.t(
                "nessun firewall che blocca rilevato",
                "no blocking firewall detected",
            ));
        }
        self.dim(self.t(
            "Se dal PC host ricevi 'connection refused': servizio fermo / IP sbagliato. Se va in timeout: firewall (Windows o VM).",
            "If the host PC gets 'connection refused': service stopped / wrong IP. If it times out: firewall (Windows or VM).",
        ));
        Ok(())
    }

    // ------------------------------------------------------------ status / url
    fn show_url(&self, c: &InstallConf) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut token = read_token(&self.data);
        while token.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(500));
            token = read_token(&self.data);
        }
        self.title(self.t("Indirizzo", "Address"));
        let Some(token) = token else {
            self.warn(self.t(
                "token non ancora creato: il servizio è partito?",
                "token not created yet: did the service start?",
            ));
            return;
        };
        let ifaces = list_ifaces();
        for u in access_urls(c, &token, &ifaces) {
            self.say(&format!("  {}", self.paint("1;32", &u)));
        }
        if uses_tls(c, &ifaces) {
            match crate::tls::stored_fingerprint(&self.data) {
                Some(fp) => self.say(&format!("  CA certificate SHA-256: {fp}")),
                None => self.dim(self.t(
                    "  (CA HTTPS non ancora creata: la crea il servizio all'avvio)",
                    "  (HTTPS CA not created yet: the service creates it at startup)",
                )),
            }
            self.https_note();
            for ip in uncertifiable_ips(c, &ifaces) {
                self.warn(&format!(
                    "{ip}: {}",
                    self.t(
                        "non è un indirizzo privato/locale: la CA di spacehound non può certificarlo, i browser rifiuteranno HTTPS su questo indirizzo.",
                        "not a private/local address: the spacehound CA cannot certify it, browsers will reject HTTPS on this address.",
                    )
                ));
            }
        }
        if c.expose == Expose::Local {
            self.dim(&format!(
                "  {}  ssh -L {p}:127.0.0.1:{p} {}@<ip>   {}",
                self.t("Da un altro PC:", "From another PC:"),
                self.user.name,
                self.t("poi apri lo stesso link", "then open the same link"),
                p = c.port
            ));
        }
        self.dim(&format!(
            "  {}",
            self.t(
                "Il link contiene il token: non condividerlo. Rigeneralo dal menu se serve.",
                "The link contains the token: don't share it. Regenerate it from the menu if needed."
            )
        ));
    }

    fn do_status(&self) -> Result<()> {
        let c = self.load();
        self.title(self.t("Stato", "Status"));
        if !self.installed() {
            self.warn(self.t("spacehound non installato", "spacehound not installed"));
            return Ok(());
        }
        let expose = match &c.expose {
            Expose::Local => "local".to_string(),
            Expose::Iface(i) => format!("iface ({i})"),
            Expose::All => "all".to_string(),
        };
        self.say(&format!(
            "  {}: {} · {}: {expose} · {}: {} · {}: {}",
            self.t("Permessi", "Permissions"),
            if c.mode == Mode::Root { "root" } else { "user" },
            self.t("Esposizione", "Exposure"),
            self.t("Porta", "Port"),
            c.port,
            self.t("Avvio", "Startup"),
            if c.autostart == Autostart::Service {
                "service"
            } else {
                "manual"
            },
        ));
        if c.autostart == Autostart::Service {
            match self.service_active(c.mode) {
                Some(true) => self.ok(self.t("servizio attivo", "service running")),
                Some(false) => self.warn(self.t("servizio fermo", "service stopped")),
                None => self.dim(&format!(
                    "  (SPACEHOUND_TEST_HOME: systemctl {})",
                    self.t("saltato", "skipped")
                )),
            }
        }
        let procs = self.server_procs();
        if procs.is_empty() {
            self.warn(self.t(
                "nessun processo spacehound in esecuzione",
                "no spacehound process running",
            ));
        } else {
            let pids: Vec<String> = procs.iter().map(|p| p.pid.to_string()).collect();
            self.ok(&format!(
                "{} (pid {})",
                self.t("processo in esecuzione", "process running"),
                pids.join(", ")
            ));
        }
        let filter = format!("sport = :{}", c.port);
        for l in self
            .output(&["ss", "-Hltn", &filter])
            .unwrap_or_default()
            .lines()
        {
            if let Some(addr) = l.split_whitespace().nth(3) {
                self.say(&format!(
                    "  {} {addr}",
                    self.t("in ascolto su", "listening on")
                ));
            }
        }
        self.index_info();
        if let Some((used, total, pct, free)) = self.disk_line() {
            self.say(&format!(
                "  {}: {} {used} {} {total} ({pct}), {} {free}",
                self.t("Disco /", "Disk /"),
                self.t("usati", "used"),
                self.t("di", "of"),
                self.t("liberi", "free")
            ));
        }
        self.show_url(&c);
        Ok(())
    }

    fn index_info(&self) {
        let db = self.data.join("index.db");
        if !db.exists() {
            self.say(&format!(
                "  {}",
                self.t("Indice: non ancora creato", "Index: not created yet")
            ));
            return;
        }
        let meta = crate::index::open_existing(&db).ok().and_then(|con| {
            let mut st = con.prepare("SELECT k, v FROM meta").ok()?;
            let rows = st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .ok()?
                .filter_map(Result::ok)
                .collect::<std::collections::HashMap<_, _>>();
            Some(rows)
        });
        let Some(m) = meta.filter(|m| m.contains_key("files")) else {
            self.say(&format!(
                "  {}",
                self.t("Indice non leggibile", "Index not readable")
            ));
            return;
        };
        let sep = if self.lang == Lang::It { '.' } else { ',' };
        let get = |k: &str| m.get(k).cloned().unwrap_or_default();
        let when = get("scanned_at");
        let when = self
            .output(&["date", "-d", &format!("@{when}"), "+%d/%m %H:%M"])
            .map_or(when, |s| s.trim().to_string());
        self.say(&format!(
            "  {}: {} {}, {} {}, {} {when} ({}s)",
            self.t("Indice", "Index"),
            thousands(&get("files"), sep),
            self.t("file", "files"),
            thousands(&get("dirs"), sep),
            self.t("cartelle", "folders"),
            self.t("scansione del", "scanned on"),
            get("duration")
        ));
    }

    fn do_service(&self) -> Result<()> {
        let c = self.load();
        if !self.installed() {
            self.warn(self.t("non installato", "not installed"));
            return Ok(());
        }
        let choice = self.choose(
            self.t("Azione:", "Action:"),
            3,
            &[
                self.t("avvia", "start"),
                self.t("ferma", "stop"),
                self.t("riavvia", "restart"),
                self.t("log (ultime 40 righe)", "log (last 40 lines)"),
            ],
        )?;
        if c.autostart == Autostart::Service {
            if choice == 4 {
                return self.journal(c.mode, "40");
            }
            let action = ["start", "stop", "restart"][choice - 1];
            if self.systemctl(c.mode, &[action, UNIT], false)? {
                self.ok(self.t("fatto", "done"));
            }
        } else {
            match choice {
                1 => self.start_manual(&c)?,
                2 => {
                    self.stop_all()?;
                    self.ok(self.t("fermato", "stopped"));
                }
                3 => {
                    self.stop_all()?;
                    self.start_manual(&c)?;
                }
                _ => self.tail(&self.data.join("server.log"), 40),
            }
        }
        Ok(())
    }

    /// "Aggiorna": copy this binary again (root mode) / point the unit at it, then restart.
    fn do_update(&self) -> Result<()> {
        let c = self.load();
        self.title(self.t("Aggiorna", "Update"));
        if !self.installed() {
            self.warn(self.t("non installato", "not installed"));
            return Ok(());
        }
        let real = std::fs::canonicalize(&self.exe).unwrap_or_else(|_| self.exe.clone());
        if is_deb_bin(&real) {
            self.warn(self.t(
                "spacehound è installato dal pacchetto .deb: per aggiornarlo installa il nuovo .deb \
                 (sudo apt install ./spacehound_<versione>-1_<arch>.deb, o dpkg -i), poi riavvia il servizio.",
                "spacehound was installed from the .deb package: to update it install the newer .deb \
                 (sudo apt install ./spacehound_<version>-1_<arch>.deb, or dpkg -i), then restart the service.",
            ));
            return Ok(());
        }
        let target = self.run_exe(&c);
        self.say(&format!(
            "  spacehound {VERSION}: {} -> {}",
            self.exe.display(),
            target.display()
        ));
        if c.mode == Mode::Root && target != Path::new(ROOT_BIN) {
            self.dim(self.t(
                "Il servizio usa un binario di sistema: aggiornalo con il gestore pacchetti.",
                "The service uses a system binary: update it with the package manager.",
            ));
        }
        let q = self.t(
            "Procedo (il servizio verrà riavviato)?",
            "Proceed (the service will be restarted)?",
        );
        if !self.yesno(q, true)? {
            return Ok(());
        }
        if c.mode == Mode::Root {
            self.need_sudo()?;
        }
        self.stop_all()?;
        if c.mode == Mode::Root {
            self.copy_root_bin()?;
        }
        if c.autostart == Autostart::Service {
            if c.mode == Mode::Root {
                self.write_root_file(SYS_UNIT, &system_unit(&c, &target, &self.user))?;
            } else {
                std::fs::write(&self.user_unit, user_unit(&c, &target))
                    .with_context(|| format!("write {}", self.user_unit.display()))?;
            }
            self.systemctl(c.mode, &["daemon-reload"], false)?;
            self.systemctl(c.mode, &["restart", UNIT], false)?;
            self.check_started(c.mode)?;
        } else {
            self.start_manual(&c)?;
        }
        self.ok(self.t("aggiornato", "updated"));
        Ok(())
    }

    fn do_token(&self) -> Result<()> {
        let c = self.load();
        if !self.yesno(
            self.t(
                "Rigenerare il token? I vecchi link smetteranno di funzionare",
                "Regenerate the token? Old links will stop working",
            ),
            true,
        )? {
            return Ok(());
        }
        let tok = self.data.join("token");
        if std::fs::remove_file(&tok).is_err() && tok.exists() {
            self.act(true, &["rm", "-f", &tok.to_string_lossy()])?;
        }
        if c.autostart == Autostart::Service {
            self.systemctl(c.mode, &["restart", UNIT], false)?;
        } else {
            self.stop_all()?;
            self.start_manual(&c)?;
        }
        self.show_url(&c);
        Ok(())
    }

    fn do_uninstall(&self) -> Result<()> {
        self.title(self.t("Disinstallazione", "Uninstall"));
        if !self.yesno(
            self.t(
                "Rimuovere spacehound (servizio, configurazione)?",
                "Remove spacehound (service, configuration)?",
            ),
            false,
        )? {
            return Ok(());
        }
        self.systemctl(Mode::User, &["disable", "--now", UNIT], true)?;
        let _ = std::fs::remove_file(&self.user_unit);
        self.systemctl(Mode::User, &["daemon-reload"], true)?;
        if Path::new(SYS_UNIT).exists() || Path::new(ROOT_DIR).exists() {
            self.systemctl(Mode::Root, &["disable", "--now", UNIT], true)?;
            self.act(true, &["rm", "-f", SYS_UNIT])?;
            self.act(true, &["rm", "-rf", ROOT_DIR])?;
            self.systemctl(Mode::Root, &["daemon-reload"], false)?;
        }
        self.stop_all()?;
        if let Some(dir) = self.conf.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
        self.ok(self.t(
            "servizio e configurazione rimossi",
            "service and configuration removed",
        ));
        if self.data.is_dir() {
            let size = self
                .output(&["du", "-sh", &self.data.to_string_lossy()])
                .and_then(|o| o.split_whitespace().next().map(str::to_string))
                .unwrap_or_default();
            let q = format!(
                "{} ({}, {size})?",
                self.t(
                    "Cancellare anche indice e token",
                    "Delete the index and token too"
                ),
                self.data.display()
            );
            if self.yesno(&q, true)? {
                if std::fs::remove_dir_all(&self.data).is_err() {
                    self.act(true, &["rm", "-rf", &self.data.to_string_lossy()])?;
                }
                self.ok(self.t("dati rimossi", "data removed"));
            }
        }
        self.dim(self.t(
            "Eventuali regole firewall (ufw/iptables) aggiunte vanno tolte a mano.",
            "Any firewall rules (ufw/iptables) added must be removed by hand.",
        ));
        self.dim(&format!(
            "{} {}",
            self.t("Il binario resta in", "The binary stays in"),
            self.exe.display()
        ));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thousands_sep() {
        assert_eq!(thousands("1234567", '.'), "1.234.567");
        assert_eq!(thousands("123", ','), "123");
        assert_eq!(thousands("1000", ','), "1,000");
        assert_eq!(thousands("", ','), "");
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human(512), "512B");
        assert_eq!(human(1536), "1.5K");
        assert_eq!(human(3 * 1024 * 1024 * 1024), "3.0G");
    }
}
