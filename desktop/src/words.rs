//! Notifications in the language of the pages. A page tells which one it uses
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
    const KNOWN: [(&str, &str); 6] = [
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
