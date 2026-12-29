//! Spots files people rarely mean to send: private keys, password stores, cloud
//! credentials. A hint before sending, not a guarantee: it looks at names, and
//! inside small text files.

use std::{io::Read, path::Path};

/// Only small files are read; keys and credentials are small.
const READ: u64 = 256 << 10;

/// Why `path` looks like a secret, in a few words.
pub fn why(path: &Path) -> Option<&'static str> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    by_name(&name).or_else(|| {
        if !readable(&name) {
            return None;
        }
        let file = std::fs::File::open(path).ok()?;
        if file.metadata().ok()?.len() > READ {
            return None;
        }
        let mut text = zeroize::Zeroizing::new(Vec::new());
        file.take(READ).read_to_end(&mut text).ok()?;
        by_content(&text)
    })
}

fn by_name(name: &str) -> Option<&'static str> {
    let ending = name.rsplit_once('.').map_or("", |(_, e)| e);
    Some(match name {
        "id_rsa" | "id_dsa" | "id_ecdsa" | "id_ed25519" | "id_ecdsa_sk" | "id_ed25519_sk" => {
            "SSH private key"
        }
        "wallet.dat" | "keystore.json" => "crypto wallet",
        "credentials" | "credentials.json" | "client_secret.json" | "service-account.json" => {
            "cloud credentials"
        }
        "kubeconfig" => "Kubernetes access",
        "logins.json" | "key4.db" | "login data" => "saved browser passwords",
        "secrets.yaml" | "secrets.yml" | "secrets.json" | "secrets.toml" => "secrets file",
        _ if name.starts_with("client_secret_") && ending == "json" => "cloud credentials",
        _ => match ending {
            "env" => "settings with secrets",
            "kdbx" | "kdb" | "agilekeychain" | "opvault" | "1pux" => "password store",
            "ppk" => "SSH private key",
            "p12" | "pfx" | "jks" => "certificate with its private key",
            "ovpn" => "VPN access",
            "tfstate" => "Terraform state, often with secrets",
            _ => return None,
        },
    })
}

fn readable(name: &str) -> bool {
    match name.rsplit_once('.') {
        None => true,
        Some((_, ending)) => matches!(
            ending,
            "txt"
                | "json"
                | "yaml"
                | "yml"
                | "toml"
                | "ini"
                | "cfg"
                | "conf"
                | "config"
                | "properties"
                | "tfvars"
                | "sh"
                | "ps1"
                | "bat"
                | "py"
                | "js"
                | "ts"
                | "ipynb"
                | "rb"
                | "php"
                | "go"
                | "java"
                | "cs"
                | "rs"
                | "md"
                | "pem"
                | "key"
                | "crt"
                | "cer"
                | "asc"
                | "xml"
                | "bak"
                | "old"
        ),
    }
}

fn by_content(text: &[u8]) -> Option<&'static str> {
    let has = |what: &str| find(text, what.as_bytes()).next().is_some();
    // Covers RSA, EC, OPENSSH, ENCRYPTED and PGP keys.
    if has("-----BEGIN ") && (has("PRIVATE KEY-----") || has("PRIVATE KEY BLOCK-----")) {
        return Some("private key");
    }
    // A known prefix followed by enough of the right characters.
    let token = |prefix: &str, least: usize| {
        find(text, prefix.as_bytes()).any(|at| {
            let before = at.checked_sub(1).map(|i| text[i]);
            let long = text[at + prefix.len()..]
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                .count();
            long >= least && before.is_none_or(|b| !b.is_ascii_alphanumeric())
        })
    };
    if token("AKIA", 16) || token("ASIA", 16) {
        return Some("AWS access key");
    }
    if token("ghp_", 30) || token("github_pat_", 30) || token("glpat-", 20) {
        return Some("Git hosting token");
    }
    if token("tskey-", 20) {
        return Some("Tailscale key");
    }
    if token("GOCSPX-", 20) || (has("\"private_key\"") && has("\"client_email\"")) {
        return Some("cloud credentials");
    }
    if token("sk-ant-", 20) || token("sk-proj-", 20) || token("sk_live_", 20) || token("hf_", 30) {
        return Some("API key");
    }
    if token("xoxb-", 20) || token("xoxp-", 20) {
        return Some("Slack token");
    }
    None
}

fn find<'a>(text: &'a [u8], what: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    text.windows(what.len())
        .enumerate()
        .filter(move |(_, w)| *w == what)
        .map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_contents_give_secrets_away() {
        let dir = tempfile::tempdir().unwrap();
        let check = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            why(&path)
        };
        assert_eq!(check("id_ed25519", ""), Some("SSH private key"));
        assert_eq!(check("prod.env", "A=1"), Some("settings with secrets"));
        assert_eq!(check("Passwords.KDBX", ""), Some("password store"));
        // Built from pieces, so this file does not look like a secret itself.
        let pem = format!("-----BEGIN {} KEY-----\nabc", "EC PRIVATE");
        assert_eq!(check("server.pem", &pem), Some("private key"));
        let aws = format!("key = {}{}", "AKIA", "A".repeat(16));
        assert_eq!(check("notes.txt", &aws), Some("AWS access key"));

        assert_eq!(check("id_ed25519.pub", "ssh-ed25519 AAAA"), None);
        assert_eq!(check("cert.pem", "-----BEGIN CERTIFICATE-----"), None);
        assert_eq!(check("notes.txt", "AKIA is a prefix"), None);
        assert_eq!(check("photo.jpg", &aws), None, "only text is read");
        assert_eq!(check("report.docx", ""), None);
    }
}
