//! Cleanup suggestions (port of `_suggestions()`): well-known space hogs
//! with a hint on how to reclaim them.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// Stable identifier (for translations and the UI).
    pub key: &'static str,
    pub path: PathBuf,
    pub label_it: &'static str,
    pub hint_it: &'static str,
}

fn s(
    key: &'static str,
    path: PathBuf,
    label_it: &'static str,
    hint_it: &'static str,
) -> Suggestion {
    Suggestion {
        key,
        path,
        label_it,
        hint_it,
    }
}

/// The same 33 entries, in the same order, as the Python `_suggestions()`.
pub fn suggestions(home: &Path) -> Vec<Suggestion> {
    // Python builds these with f"{H}/..." on the home string.
    let h = home.to_string_lossy();
    let home = |rel: &str| PathBuf::from(format!("{h}{rel}"));
    let abs = PathBuf::from;
    vec![
        s(
            "cache",
            home("/.cache"),
            "Cache applicazioni utente",
            "rm -rf ~/.cache/*  (si ricrea da sola)",
        ),
        s(
            "trash",
            home("/.local/share/Trash"),
            "Cestino",
            "svuota cestino (cancellare in Thunar NON libera spazio finche' c'e' il cestino)",
        ),
        s(
            "apt_archives",
            abs("/var/cache/apt/archives"),
            "Pacchetti .deb scaricati",
            "sudo apt clean",
        ),
        s("journal", abs("/var/log/journal"), "Log systemd", "sudo journalctl --vacuum-size=100M"),
        s("var_log", abs("/var/log"), "Log di sistema", "sudo find /var/log -name '*.gz' -delete"),
        s(
            "snaps",
            abs("/var/lib/snapd/snaps"),
            "Snap (anche revisioni vecchie)",
            "snap list --all | awk '/disabled/{print $1, $3}' -> sudo snap remove <nome> --revision <rev>",
        ),
        s(
            "docker",
            abs("/var/lib/docker"),
            "Docker (immagini, volumi, build cache)",
            "docker system prune -a --volumes",
        ),
        s("podman", home("/.local/share/containers"), "Podman", "podman system prune -a"),
        s(
            "postgresql",
            abs("/var/lib/postgresql"),
            "PostgreSQL (DB Metasploit)",
            "msfdb / psql: elimina workspace vecchi",
        ),
        s("msf4", home("/.msf4"), "Metasploit (loot, log)", "~/.msf4/loot, ~/.msf4/logs"),
        s(
            "wordlists",
            abs("/usr/share/wordlists"),
            "Wordlists",
            "rockyou.txt & co: decomprimi solo quelle che usi",
        ),
        s(
            "kernel_modules",
            abs("/usr/lib/modules"),
            "Moduli kernel (anche kernel vecchi)",
            "sudo apt autoremove --purge",
        ),
        s("tmp", abs("/tmp"), "Temporanei", ""),
        s("var_tmp", abs("/var/tmp"), "Temporanei persistenti", ""),
        s("downloads", home("/Downloads"), "Download", ""),
        s("pip", home("/.cache/pip"), "Cache pip", "pip cache purge"),
        s("npm", home("/.npm"), "Cache npm", "npm cache clean --force"),
        s("go_build", home("/.cache/go-build"), "Cache build Go", "go clean -cache"),
        s("go_mod", home("/go/pkg/mod"), "Moduli Go", "go clean -modcache"),
        s(
            "cargo_registry",
            home("/.cargo/registry"),
            "Registry Cargo",
            "cargo cache -a (o rm -rf)",
        ),
        s("rustup", home("/.rustup"), "Toolchain Rust", "rustup toolchain list / uninstall"),
        s("gradle", home("/.gradle/caches"), "Cache Gradle", ""),
        s("maven", home("/.m2/repository"), "Repository Maven", ""),
        s("playwright", home("/.cache/ms-playwright"), "Browser Playwright", ""),
        s("vscode", home("/.vscode/extensions"), "Estensioni VS Code", ""),
        s("firefox", home("/.mozilla"), "Profilo Firefox (cache inclusa)", ""),
        s("burp", home("/.BurpSuite"), "Burp Suite (progetti, jar)", ""),
        s("zap", home("/.ZAP"), "OWASP ZAP", ""),
        s("wine", home("/.wine"), "Wine prefix", ""),
        s("pipenv", home("/.local/share/virtualenvs"), "Virtualenv pipenv", ""),
        s("huggingface", home("/.cache/huggingface"), "Modelli HuggingFace", ""),
        s("crash", abs("/var/crash"), "Crash dump", ""),
        s(
            "apt_lists",
            abs("/var/lib/apt/lists"),
            "Liste apt",
            "sudo apt clean (si rigenerano con apt update)",
        ),
    ]
}
