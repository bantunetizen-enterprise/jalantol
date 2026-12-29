//! "Send to Jalantol" in the file manager's right-click menu, for this account
//! only: files in the user's own folders, no administrator rights, no registry.
//!
//! Every entry starts the desktop app with `--send` and the selected paths as
//! separate arguments, so no file name is ever read as a command.

use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub const NAME: &str = "Send to Jalantol";
/// In every file this writes, so it only replaces and removes its own.
#[cfg_attr(windows, allow(dead_code))]
const MARK: &str = "Written by Jalantol";

/// One file that adds the entry to a file manager.
#[cfg_attr(windows, allow(dead_code))]
struct Entry {
    /// The file manager, for messages.
    app: &'static str,
    path: PathBuf,
    text: String,
    executable: bool,
}

/// The desktop app next to this program.
fn desktop_app() -> Result<PathBuf> {
    let name = if cfg!(windows) {
        "jalantol-desktop.exe"
    } else {
        "jalantol-desktop"
    };
    let here = std::env::current_exe()?.canonicalize()?;
    let app = here.with_file_name(name);
    ensure!(
        app.is_file(),
        "the menu opens the desktop app: keep {name} next to {}",
        here.display()
    );
    Ok(PathBuf::from(crate::server::shown(&app)))
}

/// A word for /bin/sh.
#[cfg_attr(windows, allow(dead_code))]
fn sh(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// A word on an `Exec=` line of a desktop entry, where `%` and `\` are special.
#[cfg_attr(windows, allow(dead_code))]
fn exec(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            // Escaped for the quoted word, then once more for the value.
            '"' | '`' | '$' => out.extend(['\\', '\\', c]),
            '\\' => out.push_str(r"\\\\"),
            '%' => out.push_str("%%"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux(app: &str, data: &Path) -> Vec<Entry> {
    let entry = |app, path: &str, text, executable| Entry {
        app,
        path: data.join(path),
        text,
        executable,
    };
    vec![
        entry(
            "Files (Scripts submenu)",
            "nautilus/scripts/Send to Jalantol",
            format!(
                "#!/bin/sh\n# {MARK}. Files passes the selection as arguments.\nexec {} --send \"$@\"\n",
                sh(app)
            ),
            true,
        ),
        entry(
            "Files (top level, with python3-nautilus)",
            "nautilus-python/extensions/jalantol_send.py",
            NAUTILUS.replace("{APP}", &python(app)),
            false,
        ),
        entry(
            "Dolphin",
            "kio/servicemenus/jalantol-send.desktop",
            format!(
                "[Desktop Entry]\n# {MARK}.\nType=Service\nMimeType=application/octet-stream;inode/directory;\nActions=jalantolSend;\nX-KDE-Priority=TopLevel\n\n[Desktop Action jalantolSend]\nName={NAME}…\nIcon=document-send\nExec={} --send %F\n",
                exec(app)
            ),
            // KDE runs service menus from the home folder only when executable.
            true,
        ),
        entry(
            "Nemo",
            "nemo/actions/jalantol-send.nemo_action",
            format!(
                "[Nemo Action]\n# {MARK}.\nName={NAME}…\nComment=Send the selected files to another device\nExec={} --send %F\nIcon-Name=document-send\nSelection=notnone\nExtensions=any;\nQuote=double\n",
                exec(app)
            ),
            false,
        ),
    ]
}

/// A Python string literal.
#[cfg_attr(windows, allow(dead_code))]
fn python(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg_attr(windows, allow(dead_code))]
const NAUTILUS: &str = r#"# Written by Jalantol. Adds "Send to Jalantol" to the Files menu.
import subprocess

from gi.repository import GObject, Nautilus

APP = {APP}


class JalantolSend(GObject.GObject, Nautilus.MenuProvider):
    def send(self, _item, paths):
        subprocess.Popen([APP, "--send", *paths], start_new_session=True)

    def get_file_items(self, *args):
        # Older versions pass the window first.
        paths = [f.get_location().get_path() for f in args[-1]]
        if not paths or None in paths:
            return []
        item = Nautilus.MenuItem(name="Jalantol::send", label="Send to Jalantol…")
        item.connect("activate", self.send, paths)
        return [item]

    def get_background_items(self, *args):
        return []
"#;

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac(app: &str, library: &Path) -> Vec<Entry> {
    let xml = |text: &str| {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let contents = library.join("Services/Send to Jalantol.workflow/Contents");
    let head = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!-- {MARK}. -->\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\n"
    );
    let command = xml(&format!("exec {} --send \"$@\"", sh(app)));
    vec![
        Entry {
            app: "Finder (Quick Actions)",
            path: contents.join("Info.plist"),
            text: format!(
                "{head}<key>NSServices</key><array><dict>\n<key>NSMenuItem</key><dict><key>default</key><string>{NAME}</string></dict>\n<key>NSMessage</key><string>runWorkflowAsService</string>\n<key>NSSendFileTypes</key><array><string>public.item</string></array>\n</dict></array>\n</dict></plist>\n"
            ),
            executable: false,
        },
        Entry {
            app: "Finder (Quick Actions)",
            path: contents.join("document.wflow"),
            text: format!(
                "{head}<key>AMApplicationBuild</key><string>523</string>\n<key>AMApplicationVersion</key><string>2.10</string>\n<key>AMDocumentVersion</key><string>2</string>\n<key>actions</key><array><dict><key>action</key><dict>\n<key>ActionBundlePath</key><string>/System/Library/Automator/Run Shell Script.action</string>\n<key>ActionName</key><string>Run Shell Script</string>\n<key>ActionParameters</key><dict>\n<key>COMMAND_STRING</key><string>{command}</string>\n<key>CheckedForUserDefaultShell</key><true/>\n<key>inputMethod</key><integer>1</integer>\n<key>shell</key><string>/bin/sh</string>\n<key>source</key><string></string>\n</dict>\n<key>BundleIdentifier</key><string>com.apple.RunShellScript</string>\n<key>ClassName</key><string>RunShellScriptAction</string>\n<key>isViewVisible</key><true/>\n</dict></dict></array>\n<key>connectors</key><dict/>\n<key>workflowMetaData</key><dict>\n<key>serviceInputTypeIdentifier</key><string>com.apple.Automator.fileSystemObject</string>\n<key>serviceOutputTypeIdentifier</key><string>com.apple.Automator.nothing</string>\n<key>serviceProcessesInput</key><integer>0</integer>\n<key>workflowTypeIdentifier</key><string>com.apple.Automator.servicesMenu</string>\n</dict>\n</dict></plist>\n"
            ),
            executable: false,
        },
    ]
}

#[cfg(not(windows))]
fn entries(app: &Path) -> Result<Vec<Entry>> {
    let app = app.to_str().context("unsupported folder name")?;
    ensure!(
        !app.contains(['\n', '\r']),
        "move Jalantol to a folder without line breaks in its name"
    );
    #[cfg(target_os = "macos")]
    return Ok(mac(
        app,
        &dirs::home_dir().context("no home folder")?.join("Library"),
    ));
    #[cfg(not(target_os = "macos"))]
    Ok(linux(app, &dirs::data_dir().context("no home folder")?))
}

/// True when `path` is one of ours, or free.
#[cfg_attr(windows, allow(dead_code))]
fn ours(path: &Path) -> Result<bool> {
    match fs::read(path) {
        Ok(text) => Ok(String::from_utf8_lossy(&text).contains(MARK)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

#[cfg_attr(windows, allow(dead_code))]
fn write(entries: &[Entry]) -> Result<()> {
    for entry in entries {
        if !ours(&entry.path)? {
            bail!(
                "{} exists and Jalantol did not write it; move it away first",
                entry.path.display()
            );
        }
    }
    for entry in entries {
        fs::create_dir_all(entry.path.parent().context("no folder")?)?;
        crate::files::durable_write(&entry.path, entry.text.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if entry.executable { 0o755 } else { 0o644 };
            fs::set_permissions(&entry.path, fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

#[cfg_attr(windows, allow(dead_code))]
fn erase(entries: &[Entry]) -> Result<bool> {
    let mut found = false;
    for entry in entries {
        if entry.path.exists() && ours(&entry.path)? {
            fs::remove_file(&entry.path)?;
            found = true;
            // The bundle this made on macOS; others' files keep a folder.
            if entry.path.parent().is_some_and(|p| p.ends_with("Contents")) {
                let contents = entry.path.parent().unwrap();
                if fs::remove_dir(contents).is_ok() {
                    let _ = fs::remove_dir(contents.parent().unwrap());
                }
            }
        }
    }
    Ok(found)
}

#[cfg(windows)]
mod send_to {
    use super::*;
    use std::os::windows::process::CommandExt;

    pub fn path() -> Result<PathBuf> {
        Ok(dirs::config_dir()
            .context("no AppData folder")?
            .join(r"Microsoft\Windows\SendTo\Jalantol.lnk"))
    }

    /// Runs a fixed script; paths travel in the environment, never in its text.
    fn script(text: &str, app: &Path) -> Result<String> {
        let out = crate::child::command("powershell.exe")
            .env("JT_LINK", path()?)
            .env("JT_APP", app)
            .args(["-NoProfile", "-NonInteractive", "-Command", text])
            .creation_flags(0x0800_0000)
            .output()
            .context("run PowerShell")?;
        ensure!(
            out.status.success(),
            "could not change the Send to menu: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    pub fn install(app: &Path) -> Result<()> {
        script(
            "$ErrorActionPreference='Stop'; $l=(New-Object -ComObject WScript.Shell).CreateShortcut($env:JT_LINK); $l.TargetPath=$env:JT_APP; $l.Arguments='--send'; $l.Description='Send to another device with Jalantol'; $l.Save()",
            app,
        )
        .map(drop)
    }

    pub fn target() -> Result<String> {
        script(
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8; (New-Object -ComObject WScript.Shell).CreateShortcut($env:JT_LINK).TargetPath",
            Path::new(""),
        )
    }
}

pub fn install() -> Result<()> {
    let app = desktop_app()?;
    #[cfg(windows)]
    {
        send_to::install(&app)?;
        println!("Added Jalantol to Send to, in the right-click menu of files and folders.");
        println!("On Windows 11 it is under Show more options (Shift+F10).");
    }
    #[cfg(not(windows))]
    {
        let entries = entries(&app)?;
        write(&entries)?;
        let mut last = "";
        for entry in &entries {
            if entry.app != last {
                println!("Added {NAME:?} to {}", entry.app);
            }
            last = entry.app;
        }
        #[cfg(target_os = "macos")]
        {
            // Finder otherwise notices new services only after a while.
            let _ = crate::child::command("/System/Library/CoreServices/pbs")
                .arg("-update")
                .status();
            println!(
                "If it is missing, turn it on in System Settings > Keyboard > Keyboard Shortcuts > Services."
            );
        }
        #[cfg(not(target_os = "macos"))]
        println!(
            "The top-level entry in Files needs python3-nautilus (sudo apt install python3-nautilus) and `nautilus -q` once."
        );
    }
    Ok(())
}

pub fn remove() -> Result<()> {
    #[cfg(windows)]
    let found = match fs::remove_file(send_to::path()?) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    // Only the places matter for removing, so the desktop app may be gone.
    #[cfg(not(windows))]
    let found = erase(&entries(Path::new(""))?)?;
    println!(
        "{}",
        if found {
            "Removed the right-click entry."
        } else {
            "There is no right-click entry."
        }
    );
    Ok(())
}

/// `installed`, `outdated` (it opens another copy of the app) or `missing`.
pub fn status() -> Result<&'static str> {
    let app = desktop_app()?;
    #[cfg(windows)]
    {
        if !send_to::path()?.exists() {
            return Ok("missing");
        }
        let same = send_to::target()?.eq_ignore_ascii_case(&app.to_string_lossy());
        Ok(if same { "installed" } else { "outdated" })
    }
    #[cfg(not(windows))]
    {
        let entries = entries(&app)?;
        let same = |e: &Entry| fs::read(&e.path).is_ok_and(|t| t == e.text.as_bytes());
        Ok(if entries.iter().all(same) {
            "installed"
        } else if entries.iter().any(|e| e.path.exists()) {
            "outdated"
        } else {
            "missing"
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ODD: &str = "/home/a b/it's \"100%\" $x\\y/jalantol-desktop";

    #[test]
    fn entries_are_written_replaced_and_removed_but_never_someone_elses() {
        let dir = tempfile::tempdir().unwrap();
        for entries in [linux(ODD, dir.path()), mac(ODD, dir.path())] {
            write(&entries).unwrap();
            write(&entries).unwrap();
            assert!(entries.iter().all(|e| e.path.is_file()));
            fs::write(&entries[1].path, "someone else's").unwrap();
            assert!(write(&entries).is_err());
            assert!(erase(&entries).unwrap());
            assert!(!entries[0].path.exists() && entries[1].path.exists());
            fs::remove_file(&entries[1].path).unwrap();
            assert!(!erase(&entries).unwrap());
        }
    }

    #[test]
    fn odd_folder_names_are_quoted() {
        let all = linux(ODD, Path::new("/d"));
        assert!(
            all[0]
                .text
                .contains(r#"exec '/home/a b/it'\''s "100%" $x\y/jalantol-desktop' --send "$@""#),
            "{}",
            all[0].text
        );
        assert!(
            all[1]
                .text
                .contains(r#"APP = "/home/a b/it's \"100%\" $x\\y/jalantol-desktop""#),
            "{}",
            all[1].text
        );
        assert!(
            all[2].text.contains(
                r#"Exec="/home/a b/it's \\"100%%\\" \\$x\\\\y/jalantol-desktop" --send %F"#
            ),
            "{}",
            all[2].text
        );
    }

    /// The script gets odd file names as they are, one argument each.
    #[cfg(unix)]
    #[test]
    fn the_script_passes_names_through() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("it's $(app)");
        fs::write(
            &app,
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s|' \"$a\"; done\n",
        )
        .unwrap();
        fs::set_permissions(&app, fs::Permissions::from_mode(0o755)).unwrap();
        let entry = &linux(app.to_str().unwrap(), dir.path())[0];
        write(std::slice::from_ref(entry)).unwrap();
        let out = std::process::Command::new("/bin/sh")
            .arg(&entry.path)
            .args(["a b", "$(touch x)", "-rf", "é;'\""])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "--send|a b|$(touch x)|-rf|é;'\"|"
        );
    }
}
