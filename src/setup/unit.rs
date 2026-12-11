//! systemd units (port of `install_service` of DiskWatch's installer) and the binary
//! the root-mode service runs.

use super::conf::{server_args, InstallConf, Mode};
use crate::env::RealUser;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const UNIT: &str = "spacehound.service";
/// Root-owned copy run by the system service when the binary lives in a user-writable place.
pub const ROOT_BIN: &str = "/usr/local/lib/spacehound/spacehound";
pub const SYS_UNIT: &str = "/etc/systemd/system/spacehound.service";

const DESCRIPTION: &str = "spacehound - disk space analyzer (web UI)";

/// The binary a service of `mode` must run. A root service never runs a
/// user-writable file: only a root-owned, not group/world-writable binary in
/// `/usr/bin` or `/usr/local/bin` (a distro package) is used in place,
/// anything else is copied to [`ROOT_BIN`].
pub fn exec_path(mode: Mode, current_exe: &Path) -> PathBuf {
    match mode {
        Mode::User => current_exe.to_path_buf(),
        Mode::Root => trusted_system_bin(current_exe).unwrap_or_else(|| PathBuf::from(ROOT_BIN)),
    }
}

/// Path of the binary installed by the Debian package.
pub const DEB_BIN: &str = "/usr/bin/spacehound";

/// True when `exe` (already resolved) is the packaged binary: updates then go through apt/dpkg.
pub fn is_deb_bin(exe: &Path) -> bool {
    exe == Path::new(DEB_BIN)
}

fn trusted_system_bin(exe: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(exe).ok()?;
    let dir = real.parent()?;
    if dir != Path::new("/usr/bin") && dir != Path::new("/usr/local/bin") {
        return None;
    }
    let root_safe =
        |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0);
    (root_safe(&real) && root_safe(dir)).then_some(real)
}

/// Quote one word for a systemd `ExecStart=`/`Environment=` line: `%` and `$`
/// are doubled (no specifier / variable expansion), words with anything but
/// plain characters go in double quotes with C escapes.
pub fn systemd_quote(s: &str) -> String {
    quote(s, true)
}

/// Quote a `NAME=value` assignment for `Environment=`: like [`systemd_quote`]
/// but `$` stays literal (no variable expansion there).
pub fn systemd_env_quote(s: &str) -> String {
    quote(s, false)
}

fn quote(s: &str, double_dollar: bool) -> String {
    let plain = !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+:,@=".contains(c));
    if plain {
        return s.to_string();
    }
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '"' => o.push_str("\\\""),
            '%' => o.push_str("%%"),
            '$' if double_dollar => o.push_str("$$"),
            '\n' => o.push_str("\\n"),
            '\t' => o.push_str("\\t"),
            c if c.is_control() => o.push_str(&format!("\\x{:02x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn exec_start(c: &InstallConf, exe: &Path) -> String {
    std::iter::once(exe.to_string_lossy().into_owned())
        .chain(server_args(c))
        .map(|w| systemd_quote(&w))
        .collect::<Vec<_>>()
        .join(" ")
}

const SERVICE_TAIL: &str = "Restart=on-failure\nRestartSec=5\nNice=10\nIOSchedulingClass=idle\n";

pub fn user_unit(c: &InstallConf, exe: &Path) -> String {
    format!(
        "[Unit]\nDescription={DESCRIPTION}\n\n\
         [Service]\nType=simple\nExecStart={}\n{SERVICE_TAIL}\n\
         [Install]\nWantedBy=default.target\n",
        exec_start(c, exe)
    )
}

pub fn system_unit(c: &InstallConf, exe: &Path, user: &RealUser) -> String {
    let data = user.home.join(".cache").join("spacehound");
    format!(
        "[Unit]\nDescription={DESCRIPTION}\nWants=network-online.target\nAfter=network-online.target\n\n\
         [Service]\nType=simple\nUser=root\n\
         # SUDO_USER: the index/token belong to {name} and the file manager runs as {name}\n\
         Environment={}\nEnvironment={}\nExecStart={}\n{SERVICE_TAIL}\n\
         [Install]\nWantedBy=multi-user.target\n",
        systemd_env_quote(&format!("SUDO_USER={}", user.name)),
        systemd_env_quote(&format!("SPACEHOUND_DATA_DIR={}", data.to_string_lossy())),
        exec_start(c, exe),
        name = user.name,
    )
}

#[cfg(test)]
mod deb_tests {
    use super::*;

    #[test]
    fn only_usr_bin_is_the_package() {
        assert!(is_deb_bin(Path::new("/usr/bin/spacehound")));
        assert!(!is_deb_bin(Path::new("/usr/local/bin/spacehound")));
        assert!(!is_deb_bin(Path::new(
            "/usr/local/lib/spacehound/spacehound"
        )));
        assert!(!is_deb_bin(Path::new("/home/u/.cargo/bin/spacehound")));
    }
}
