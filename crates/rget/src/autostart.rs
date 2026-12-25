//! "Start at login": an XDG autostart entry that starts the background service (and so the
//! tray icon) when you log in. Queued downloads continue without opening anything.

use std::path::PathBuf;

use anyhow::Context;

fn path() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(config.join("autostart").join("rget.desktop"))
}

pub fn is_enabled() -> bool {
    path().is_some_and(|p| p.exists())
}

pub fn set(on: bool) -> anyhow::Result<()> {
    let path = path().context("cannot find your config folder (HOME is not set)")?;
    if !on {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("cannot remove {}", path.display()))
            }
            _ => Ok(()),
        };
    }
    let exe = crate::instance::program().context("cannot find the rget executable")?;
    let entry = entry(&exe.display().to_string());
    std::fs::create_dir_all(path.parent().expect("has a parent"))?;
    std::fs::write(&path, entry).with_context(|| format!("cannot write {}", path.display()))
}

fn entry(exe: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=rget\nComment=Download manager (background service and tray icon)\n\
         Exec={} daemon\nIcon=rget\nTerminal=false\nNoDisplay=true\nX-GNOME-Autostart-enabled=true\n",
        quote(exe)
    )
}

/// Quoting for the Exec key of desktop entries.
fn quote(arg: &str) -> String {
    if arg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/-_.+".contains(c))
    {
        return arg.to_string();
    }
    let mut q = String::from('"');
    for c in arg.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            q.push('\\');
        }
        q.push(c);
    }
    q.push('"');
    q.replace('%', "%%")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_line() {
        assert!(entry("/usr/bin/rget").contains("\nExec=/usr/bin/rget daemon\n"));
        assert_eq!(quote("/opt/my apps/rget"), r#""/opt/my apps/rget""#);
        assert_eq!(quote("/a/$x\"%"), r#""/a/\$x\"%%""#);
    }
}
