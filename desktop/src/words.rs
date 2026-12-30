//! Notifications and the tray menu in the language of the pages. A page tells which one it uses
//! when it opens, so both always agree.

use std::sync::atomic::{AtomicBool, Ordering};

static INDONESIAN: AtomicBool = AtomicBool::new(false);

#[tauri::command]
pub fn language(id: bool) {
    INDONESIAN.store(id, Ordering::Relaxed);
}

/// The English or the Indonesian text.
pub fn either(en: String, id: String) -> String {
    if INDONESIAN.load(Ordering::Relaxed) {
        id
    } else {
        en
    }
}

/// `1 file` or `3 files`.
pub fn files(n: usize) -> String {
    let en = if n == 1 { "file" } else { "files" };
    either(format!("{n} {en}"), format!("{n} file"))
}

/// Why something was not sent. A reason nobody expected stays as it came.
pub fn why(text: &str) -> String {
    const KNOWN: [(&str, &str); 7] = [
        (
            "This computer's keyring is locked. Unlock it, and the backup starts by itself.",
            "Keyring komputer ini terkunci. Buka kuncinya, dan cadangan berjalan sendiri.",
        ),
        (
            "it is no longer on this computer",
            "tidak ada lagi di komputer ini",
        ),
        (
            "The other device declined these files",
            "Perangkat lain menolak file ini",
        ),
        (
            "Nobody on the other device answered in time; send again when someone is there",
            "Tidak ada yang menjawab di perangkat lain; kirim lagi saat ada orang di sana",
        ),
        ("file was not sent", "file tidak terkirim"),
        ("files were not sent", "file tidak terkirim"),
        ("Invalid access key", "Kunci akses salah"),
    ];
    let mut id = text.to_owned();
    for (en, own) in KNOWN {
        id = id.replace(en, own);
    }
    either(text.to_owned(), id)
}

/// A fixed text of the tray menu.
pub fn tray(text: &str) -> &str {
    const TEXTS: [(&str, &str); 29] = [
        ("Nothing needs attention", "Tidak ada yang perlu perhatian"),
        ("Backup is not running", "Cadangan tidak berjalan"),
        ("Backup needs attention", "Cadangan perlu perhatian"),
        (
            "A synced folder needs attention",
            "Folder yang disinkronkan perlu perhatian",
        ),
        ("Waiting for the keyring", "Menunggu keyring dibuka"),
        ("Open Jalantol", "Buka Jalantol"),
        ("Send files…", "Kirim file…"),
        ("Checking connection…", "Memeriksa koneksi…"),
        ("Open setup to connect", "Buka pengaturan untuk menyambung"),
        ("Restarting agent…", "Memulai ulang agen…"),
        ("Back up now", "Cadangkan sekarang"),
        ("Pause Drive 1 hour", "Jeda Drive 1 jam"),
        ("Resume Drive", "Lanjutkan Drive"),
        ("Pause after current file", "Jeda setelah file ini"),
        ("Open restore folder", "Buka folder pemulihan"),
        ("Reconnect Google Drive", "Sambungkan ulang Google Drive"),
        ("Not sharing a folder", "Tidak berbagi folder"),
        ("Starting share…", "Mulai berbagi…"),
        ("Sharing a folder (locked)", "Berbagi folder (terkunci)"),
        ("Stop sharing", "Berhenti berbagi"),
        ("Keep sharing", "Tetap berbagi"),
        ("drop-only inbox", "hanya menerima"),
        ("read + write", "baca + tulis"),
        ("read only", "hanya baca"),
        ("Lock Jalantol", "Kunci Jalantol"),
        ("Quit and stop agent", "Keluar dan hentikan agen"),
        ("On battery", "memakai baterai"),
        ("Metered connection", "koneksi berkuota"),
        ("GPU busy", "GPU sibuk"),
    ];
    if !INDONESIAN.load(Ordering::Relaxed) {
        return text;
    }
    TEXTS
        .iter()
        .find(|(en, _)| *en == text)
        .map_or(text, |(_, id)| id)
}
